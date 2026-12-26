#!/usr/bin/env python3
"""The live words at the text cursor of a real web page: where they are, and what becomes of them.

A scratch Bolo records a made-up hum, not the microphone, and what it "hears" is scripted: a stand-in for the
live words helper prints the words this check gives it, and a stand-in speech engine answers with
the final text. Everything else is real: the page, Accessibility, the window the words are drawn
in, key presses, clicks, scrolling and Cmd+V.

It opens page.html in a Chrome of its own (own profile). With --launch COMMAND --cdp PORT
--field CSS it starts that command instead and uses the text field of its page, such as a scratch
copy of an Electron app. Never point it at an app with somebody's own text in it.

It takes the screen for a few minutes, so it is careful with the person whose Mac it is:

  * nothing starts, not even a window, before the Mac was unused for ten minutes (--quiet);
  * at the first key press or mouse movement that is not its own the whole run stops, for good;
  * if any other app comes to the front the scratch Bolo is killed at once, and its key presses
    are dropped inside its own process unless a window of the check is in front (only_here.c);
  * --guards tests exactly that, with real windows, and has to pass first;
  * most cases end without a paste, and the clipboard is put back unless the user changed it.

It has a scratch HOME and socket and never touches an installed Bolo. Logs stay in --logs.

    cargo build && swiftc -O src/ui/BoloPill.swift -o target/bolo-pill
    python3 scripts/live-e2e/cursor_e2e.py --bolo target/debug/bolo --pill target/bolo-pill
"""

import argparse
import base64
import json
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import _thread
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "focus-e2e"))
sys.dont_write_bytecode = True
import focus_e2e  # noqa: E402
from focus_e2e import Daemon, Scratch, idle_seconds, wait_for_quiet, write_exec  # noqa: E402

CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
LINK = "https://example.com/a/link"
SAID = "so I was thinking we could move the login task"
FINAL = "So I was thinking we could move the login task."
LIVE_STUB = """#!/usr/bin/python3 -u
import json, os, sys, time
if "--ask" in sys.argv:
    print("allowed"); sys.exit()
path = os.path.expanduser("~/say.txt")
last = None
while True:
    text = open(path).read()
    if text != last:
        last = text
        print(json.dumps({"text": text, "ended": False}))
    time.sleep(0.03)
"""
STT_STUB = """#!/usr/bin/python3
import json, os, sys, time
path = os.path.expanduser("~/final.json")
for line in sys.stdin:
    final = json.load(open(path))
    texts = final["texts"]
    time.sleep(final["takes"])
    print(json.dumps({"text": texts[0] if texts else "", "latency_ms": 1}), flush=True)
    json.dump({**final, "texts": texts[1:]}, open(path, "w"))
"""


class Page:
    """A page of a browser with remote debugging (a small WebSocket client)."""

    def __init__(self, port, field):
        self.field = f"document.querySelector({json.dumps(field)})"
        end = time.monotonic() + 20
        while True:
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/json") as reply:
                    url = next(p for p in json.load(reply) if p["type"] == "page")["webSocketDebuggerUrl"]
                break
            except (OSError, StopIteration):
                if time.monotonic() > end:
                    raise
                time.sleep(0.2)
        self.sock = socket.create_connection(("127.0.0.1", port))
        path = url.split(str(port), 1)[1]
        self.sock.sendall(
            f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {base64.b64encode(os.urandom(16)).decode()}\r\nSec-WebSocket-Version: 13\r\n\r\n".encode()
        )
        self.file = self.sock.makefile("rb")
        while self.file.readline().strip():
            pass
        self.id = 0

    def cdp(self, method, **params):
        self.id += 1
        data = json.dumps({"id": self.id, "method": method, "params": params}).encode()
        mask = os.urandom(4)
        size = bytes([0x80 | len(data)]) if len(data) < 126 else bytes([0xFE]) + struct.pack(">H", len(data))
        self.sock.sendall(b"\x81" + size + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))
        while True:
            _, size = self.file.read(2)
            if size == 126:
                (size,) = struct.unpack(">H", self.file.read(2))
            elif size == 127:
                (size,) = struct.unpack(">Q", self.file.read(8))
            reply = json.loads(self.file.read(size))
            if reply.get("id") == self.id:
                return reply.get("result", {})

    def js(self, code):
        return self.cdp("Runtime.evaluate", expression=code, returnByValue=True).get("result", {}).get("value")

    def key(self, name, code, modifiers=0, *commands, text=""):
        self.cdp("Input.dispatchKeyEvent", type="keyDown", key=name, code=name, windowsVirtualKeyCode=code,
                 modifiers=modifiers, commands=list(commands), text=text)
        self.cdp("Input.dispatchKeyEvent", type="keyUp", key=name, code=name, windowsVirtualKeyCode=code)

    def type(self, text):
        self.cdp("Input.insertText", text=text)

    def clear(self):
        self.js(f"{self.field}.focus()")
        if not self.text():
            return
        self.key("a", 65, 4, "selectAll")
        self.key("Backspace", 8, 0, "deleteBackward")

    def text(self):
        return re.sub(r"[﻿​]", "", self.js(f"{self.field}.innerText")).strip()

    def caret(self):
        """The true position of the cursor on screen: x, middle of the line."""
        return self.js(
            "(() => { const s = getSelection().getRangeAt(0).cloneRange(); s.collapse(false);"
            " const all = s.getClientRects(); let r = all[all.length - 1];"
            " if (!r && s.endContainer.nodeType == 3 && s.endOffset < s.endContainer.length) {"  # before a line end
            "  s.setEnd(s.endContainer, s.endOffset + 1); r = s.getBoundingClientRect(); if (!r.height) r = null }"
            " if (!r) { let n = s.endContainer; if (n.nodeType == 1) n = n.childNodes[s.endOffset] || n.lastChild || n;"
            "  if (!n.getBoundingClientRect) n = n.parentElement; r = n.getBoundingClientRect() }"
            " const z = outerWidth / innerWidth;"
            " return [screenX + r.left * z, screenY + outerHeight - innerHeight * z + (r.top + r.height / 2) * z] })()"
        )

    def font_size(self):
        return self.js(f"parseFloat(getComputedStyle({self.field}).fontSize) * outerWidth / innerWidth")

    def box(self):
        """The field on screen: left, top, right, bottom."""
        return self.js(
            f"(() => {{ const r = {self.field}.getBoundingClientRect(), z = outerWidth / innerWidth,"
            " top = screenY + outerHeight - innerHeight * z;"
            " return [screenX + r.left * z, top + r.top * z, screenX + r.right * z, top + r.bottom * z] })()"
        )


class Bolo(Daemon):
    def __init__(self, args, lab, app, keys=False):
        self.args, self.keys, self.lab = args, keys, lab
        self.pids = [lab.pid, app.proc.pid]
        super().__init__(args.bolo)
        self.guard = lab.guard("front-guard", self.proc.pid, *self.pids)

    def close(self, name="run"):
        self.guard.kill()
        self.guard.wait()
        os.makedirs(self.args.logs, exist_ok=True)
        log = os.path.join(self.args.logs, f"{time.strftime('%H%M%S')} {name}")
        shutil.copy(self.log_path, log + ".log")
        with open(log + ".events", "w") as f:
            f.writelines(json.dumps(e) + "\n" for e in self.events)
        super().close()
        subprocess.run(["pkill", "-9", "-f", self.home + "/bin/bolo-pill"])

    def prepare(self, bin_dir, venv, env):
        write_exec(os.path.join(venv, "python"), STT_STUB)
        shutil.copy(self.args.pill, os.path.join(bin_dir, "bolo-pill"))
        helper = os.path.join(bin_dir, "Bolo Live Words.app", "Contents", "MacOS")
        os.makedirs(helper)
        write_exec(os.path.join(helper, "bolo-live"), LIVE_STUB)
        self.say("")
        env["DYLD_INSERT_LIBRARIES"] = self.lab.only_here
        env["BOLO_E2E_PIDS"] = ",".join(map(str, self.pids))
        if self.keys:
            del env["BOLO_NO_HOTKEYS"]
        return [(r'^style = "\w+"', 'style = "small"')]

    def say(self, text):
        path = os.path.join(self.home, "say.txt")
        with open(path + ".new", "w") as f:
            f.write(text)
        os.replace(path + ".new", path)

    def start(self, *final, takes=0.8):
        """Starts a dictation. The final text takes the engine `takes` seconds."""
        with open(os.path.join(self.home, "final.json"), "w") as f:
            json.dump({"takes": takes, "texts": final}, f)
        self.say("")
        self.events.clear()
        heard = self.heard
        self.command("toggle")
        self.wait(lambda: self.heard > heard + 5, 10, "the test sound")

    def finish(self):
        self.wait(lambda: self.saw(type="outcome"), 40, "an outcome")
        time.sleep(0.8)
        return next(e for e in self.events if e["type"] == "outcome")

    def place(self):
        places = [e for e in self.events if e["type"] == "place"]
        return places[-1] if places else {"at": "pill"}

    def shown(self):
        words = [e["text"] for e in self.events if e["type"] == "words"]
        return words[-1] if words else ""

    def note(self, **facts):
        self.events.append({"type": "test", "time_us": time.time_ns() // 1000, **facts})

    def until(self, where, timeout=3):
        try:
            self.wait(lambda: self.place()["at"] == where, timeout, where)
            time.sleep(0.15)
            return True
        except RuntimeError:
            return False


class Lab:
    """The check's tools, and from `open` on its windows."""

    def __init__(self, args):
        self.args = args
        self.dir = tempfile.mkdtemp(prefix="bce-", dir="/tmp")
        self.stopped = None
        self.guards = []
        self.browser = self.page = self.pid = None

        def build(name, *command):
            path = os.path.join(self.dir, name)
            subprocess.run([*command, "-o", path], check=True)
            return path

        self.input = build("input", "swiftc", "-O", os.path.join(HERE, "input.swift"))
        self.window = build("scratch_window", "clang", "-fobjc-arc", "-Wno-deprecated-declarations", "-framework",
                            "AppKit", os.path.join(HERE, "..", "focus-e2e", "scratch_window.m"))
        self.only_here = build("only_here.dylib", "clang", "-dynamiclib", "-framework", "ApplicationServices",
                               os.path.join(HERE, "only_here.c"))

    def guard(self, *command, stops=True):
        """Starts a guard. When it speaks up, the whole run stops."""
        guard = subprocess.Popen([self.input, *map(str, command)], stdout=subprocess.PIPE, text=True)
        self.guards.append(guard)
        said = guard.stdout.readline().strip()
        if said != "guarding":
            raise RuntimeError(f"{command[0]}: {said}")

        def listen():
            said = guard.stdout.readline().strip()
            if said and stops and not self.stopped:
                self.stopped = said
                _thread.interrupt_main()

        threading.Thread(target=listen, daemon=True).start()
        return guard

    def open(self):
        port = self.args.cdp or 9377
        command = self.args.launch or [
            CHROME, f"--user-data-dir={self.dir}/profile", f"--remote-debugging-port={port}", "--no-first-run",
            "--no-default-browser-check", "--window-size=760,820", "--window-position=200,60",
            "file://" + os.path.join(HERE, "page.html")]
        self.browser = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.pid = self.browser.pid
        self.page = Page(port, self.args.field)
        time.sleep(3)

    def do(self, *command):
        return subprocess.run([self.input, *map(str, command)], capture_output=True, text=True).stdout.strip()

    def to_front(self):
        for _ in range(10):
            self.do("front", self.pid)
            time.sleep(0.3)
            if self.do("front") == str(self.pid):
                return
        raise RuntimeError("the page does not come to the front")

    def overlays(self, bolo):
        """The windows with words at the cursor: the pill itself floats far higher."""
        pid = subprocess.run(["pgrep", "-f", bolo.home + "/bin/bolo-pill"], capture_output=True, text=True).stdout.split()
        frames = [list(map(int, line.split())) for p in pid for line in self.do("windows", p).splitlines()]
        return [f for f in frames if f[4] < 100]

    def snap(self, bolo, name):
        if self.args.pictures:
            pid = subprocess.run(["pgrep", "-f", bolo.home + "/bin/bolo-pill"], capture_output=True, text=True).stdout.split()
            self.do("snap", os.path.join(self.args.pictures, name + ".png"), self.pid, *pid)

    def close(self):
        for guard in self.guards:
            guard.kill()
        if self.browser:
            self.browser.kill()
            self.browser.wait()
        shutil.rmtree(self.dir, ignore_errors=True)


def near(place, caret, slack=2.5):
    if place["at"] != "cursor":
        return False
    return abs(place["x"] - caret[0]) <= slack and abs(place["y"] + place["height"] / 2 - caret[1]) <= slack


def cases(lab):
    page, do = lab.page, lab.do

    def speak(bolo, checks, text=SAID, name=None):
        """Words appear; they are at the cursor, inside the field, and not in the page."""
        before = page.text()
        checks["the cursor is found"] = bolo.until("cursor")
        bolo.say(text)
        time.sleep(0.4)
        checks["the words start at the cursor"] = near(bolo.place(), page.caret())
        frames, box = lab.overlays(bolo), page.box()
        checks["they are drawn inside the field"] = len(frames) == 1 and (
            frames[0][0] >= box[0] - 2 and frames[0][1] >= box[1] - 6
            and frames[0][0] + frames[0][2] <= box[2] + 2 and frames[0][1] + frames[0][3] <= box[3] + 6)
        size, real = bolo.place().get("font_size", 0), page.font_size()
        checks["they are as large as the text" + (f", not {size:.1f} for {real:.1f}" if abs(size - real) > 0.8 else "")] = (
            abs(size - real) <= 0.8)
        checks["the page does not have them"] = page.text() == before
        if name:
            lab.snap(bolo, name)

    def leave():
        """Ends a case about where the words are: nothing is pasted."""
        return {"kind": "not pasted"}

    def arrives(ready, timeout=6):
        end = time.monotonic() + timeout
        while not ready() and time.monotonic() < end:
            time.sleep(0.05)
        return ready()

    def finish(bolo, checks, want, undone=None):
        bolo.stop()
        outcome = bolo.finish()
        checks["nothing is drawn any more"] = not lab.overlays(bolo)
        # A busy page takes its time. Words that are missing or doubled never match.
        arrives(lambda: page.text() == want)
        checks[f"the final text is there once{'' if page.text() == want else f', not {page.text()!r}'}"] = page.text() == want
        if undone is not None:
            undo(checks, undone)
        return outcome

    def undo(checks, want):
        page.key("z", 90, 4, "undo")
        time.sleep(0.3)
        checks["one undo takes it back"] = page.text() == want

    def empty(bolo, app):
        checks = {}
        bolo.start(FINAL)
        speak(bolo, checks, name="empty")
        checks["the hint is covered"] = bolo.place().get("hint") is True
        return finish(bolo, checks, FINAL, undone=""), checks

    def after_link(bolo, app):
        checks = {}
        page.type(f"see {LINK} ")
        bolo.start(FINAL)
        speak(bolo, checks, name="after-link")
        return leave(), checks

    def link_while_speaking(bolo, app):
        checks = {}
        page.type("Hi team, ")
        bolo.start("Please look at", "and tell me what you think.")
        speak(bolo, checks, "please look at")
        subprocess.run(["pbcopy"], input=LINK, text=True, check=True)
        do("paste")
        time.sleep(0.9)
        checks["the page does not get the link yet"] = page.text() == "Hi team,"
        checks["the link shows among the words"] = bolo.shown() == f"please look at {LINK}"
        bolo.say("please look at and tell")
        time.sleep(0.2)
        bolo.say("please look at and tell me what you think")
        time.sleep(0.6)
        checks["words said after it come after it"] = bolo.shown() == f"please look at {LINK} and tell me what you think"
        lab.snap(bolo, "link-while-speaking")
        # The stand-in engine answers the parts in the order it gets them.
        outcome = finish(bolo, checks, f"Hi team, Please look at {LINK} and tell me what you think.", undone="Hi team,")
        checks["the clipboard is as before the paste"] = app("clip")["clip"] == LINK
        return outcome, checks

    def key_then_paste(bolo, app):
        checks = {}
        page.type("Hi team, ")
        bolo.start(FINAL)
        speak(bolo, checks)
        subprocess.run(["pbcopy"], input=LINK, text=True, check=True)
        bolo.note(input=do("key-paste"))
        want = f"Hi team, x{LINK}"
        arrives(lambda: LINK in bolo.shown() or page.text() == want)
        text, words = page.text(), bolo.shown()
        bolo.note(page=text, words=words)
        checks["the page has the key and the link"] = text == want
        checks["the link is not among the words"] = LINK not in words
        checks["the clipboard is as before the paste"] = app("clip")["clip"] == LINK
        return leave(), checks

    def paste_while_processing(bolo, app):
        checks = {}
        page.type("Hi team, ")
        bolo.start(FINAL, takes=3)
        speak(bolo, checks)
        subprocess.run(["pbcopy"], input=LINK + " ", text=True, check=True)
        bolo.stop()
        time.sleep(1.2)  # Bolo looks for the cursor every 0.4 s
        checks["the words are still at the cursor"] = bolo.place()["at"] == "cursor"
        do("paste")
        time.sleep(0.4)
        checks["Bolo is still processing"] = bolo.command("status") == "processing"
        checks["the page has the link at once"] = page.text() == f"Hi team, {LINK}"
        outcome = finish(bolo, checks, f"Hi team, {LINK} {FINAL}")  # presses again, while Bolo is processing
        checks["that press starts no second recording"] = sum(e.get("phase") == "recording" for e in bolo.events) == 1
        checks["the clipboard is as before the paste"] = app("clip")["clip"] == LINK + " "
        return outcome, checks

    def work_at_paste():
        """Cmd+V finds the page at work: it reads the clipboard only two seconds later."""
        page.js("document.addEventListener('keydown', function busy(e) { if (e.key != 'v') return;"
                " document.removeEventListener('keydown', busy, true);"
                " for (const t = performance.now(); performance.now() - t < 2000;); }, true)")

    def ends_during_a_paste(end):
        def run(bolo, app):
            checks = {}
            subprocess.run(["pbcopy"], input=LINK, text=True, check=True)
            bolo.start(FINAL)
            speak(bolo, checks)
            work_at_paste()
            bolo.stop()
            bolo.wait(lambda: bolo.saw(type="outcome"), 40, "an outcome")
            checks["the words wait on the clipboard"] = app("clip")["clip"] == FINAL
            end(bolo)
            bolo.proc.wait(5)
            checks["the clipboard is as before the dictation"] = app("clip")["clip"] == LINK
            return next(e for e in bolo.events if e["type"] == "outcome"), checks
        return run

    def busy_page(bolo, app):
        checks = {}
        page.type("Hi team, ")
        subprocess.run(["pbcopy"], input=LINK, text=True, check=True)
        bolo.start(FINAL)
        speak(bolo, checks)
        work_at_paste()
        outcome = finish(bolo, checks, f"Hi team, {FINAL}")
        checks["it is not called pasted before it is"] = outcome.get("detail") == "sent"
        checks["the clipboard is as before the dictation"] = arrives(lambda: app("clip")["clip"] == LINK)
        # Only now: to Bolo, words undone before it saw them have not arrived yet.
        undo(checks, "Hi team,")
        return outcome, checks

    def text_after(bolo, app):
        checks = {}
        page.type("before after")
        for _ in range(5):
            page.key("ArrowLeft", 37, 0, "moveLeft")
        bolo.start(FINAL)
        time.sleep(1)
        bolo.say(SAID)
        time.sleep(0.6)
        checks["the words are in the pill"] = bolo.place()["at"] == "pill" and not lab.overlays(bolo)
        return leave(), checks

    def selection(bolo, app):
        checks = {}
        page.type("replace me")
        page.key("a", 65, 4, "selectAll")
        bolo.start(FINAL)
        time.sleep(1)
        bolo.say(SAID)
        time.sleep(0.6)
        checks["the words are in the pill"] = bolo.place()["at"] == "pill" and not lab.overlays(bolo)
        return finish(bolo, checks, FINAL, undone="replace me"), checks

    def long_and_wrapped(bolo, app):
        checks = {}
        page.type("Please open the project board and move the login task to review and then tell the whole team. ")
        bolo.start(FINAL)
        speak(bolo, checks, " ".join([SAID] * 12), name="long")
        return leave(), checks

    def hindi(bolo, app):
        checks = {}
        page.type("नमस्ते ")
        bolo.start("कृपया कल की मीटिंग का समय बदल दीजिए।")
        speak(bolo, checks, "कृपया कल की मीटिंग का समय बदल", name="hindi")
        return leave(), checks

    def new_line(bolo, app):
        checks = {}
        page.type("first line")
        page.key("Enter", 13, 8, "insertLineBreak", text="\r")
        bolo.start(FINAL)
        speak(bolo, checks, name="new-line")
        return leave(), checks

    def zoomed(bolo, app):
        checks = {}
        for _ in range(3):
            do("zoom")
        time.sleep(1)
        checks["the page is zoomed"] = page.font_size() > 16
        try:
            bolo.start(FINAL)
            time.sleep(1.2)
            seen = bolo.place()
            checks["an empty field gets the right size or the pill"] = seen["at"] == "pill" or (
                abs(seen["font_size"] - page.font_size()) <= 0.8)
            bolo.close("a zoomed page, empty")
            bolo.__init__(bolo.args, lab, app)
            page.type("Hello ")
            time.sleep(1)
            bolo.start(FINAL)
            speak(bolo, checks, name="zoomed")
            page.clear()
            time.sleep(1.2)
            checks["emptied, it keeps the right size"] = abs(bolo.place().get("font_size", 0) - page.font_size()) <= 0.8
            bolo.say(SAID + " now")
            time.sleep(0.4)
            lab.snap(bolo, "zoomed-empty")
        finally:
            do("unzoom")
        return leave(), checks

    def click_elsewhere(bolo, app):
        checks = {}
        page.type("one two three ")
        bolo.start(FINAL)
        speak(bolo, checks)
        x, y = page.caret()
        left = page.box()[0]
        do("click", left + 30, y)
        time.sleep(0.1)
        checks["the words are gone at once"] = not lab.overlays(bolo)
        time.sleep(1.4)
        checks["with text after the cursor they are in the pill"] = bolo.place()["at"] == "pill" and not lab.overlays(bolo)
        do("click", x + 60, y)
        checks["they come back with the cursor"] = bolo.until("cursor") and near(bolo.place(), page.caret())
        return leave(), checks

    def type_and_escape(bolo, app):
        checks = {}
        page.type("start ")
        bolo.start(FINAL)
        speak(bolo, checks)
        page.type("and more ")
        time.sleep(1.2)
        checks["typed text moves the words along"] = near(bolo.place(), page.caret()) and len(lab.overlays(bolo)) == 1
        do("escape")
        time.sleep(1.2)
        checks["escape changes nothing for Bolo"] = page.text() == "start and more" and (
            bolo.command("status") != "idle")
        page.js(f"{page.field}.focus()")
        time.sleep(0.8)
        return finish(bolo, checks, f"start and more {FINAL}"), checks

    def scrolled_away(bolo, app):
        checks = {}
        for n in range(14):
            page.type(f"line {n}")
            page.key("Enter", 13, 8, "insertLineBreak", text="\r")
        page.type("end ")
        bolo.start(FINAL)
        speak(bolo, checks, "so I", name="scrolling-field")

        def scroll(lines):
            left, top, right, bottom = page.box()
            bolo.note(input=do("scroll", (left + right) / 2, (top + bottom) / 2, lines))

        def overlay_gone():
            frames = lab.overlays(bolo)
            bolo.note(overlays=frames)
            return not frames

        def placed_while_scrolled():
            place, caret, box = bolo.place(), page.caret(), page.box()
            bolo.note(place=place, caret=caret, field=box)
            return place["at"] == "pill" and not box[1] <= caret[1] <= box[3] and overlay_gone()

        def follows_caret():
            place, caret = bolo.place(), page.caret()
            bolo.note(place=place, caret=caret)
            return near(place, caret) and len(lab.overlays(bolo)) == 1

        scroll(40)
        # The pointer monitor and WindowServer report the hidden overlay asynchronously.
        checks["the words are gone at once"] = arrives(overlay_gone, timeout=0.5)
        checks["out of view they are in the pill"] = arrives(placed_while_scrolled, timeout=3)
        scroll(-40)
        checks["they come back with the cursor"] = arrives(follows_caret, timeout=3)
        return leave(), checks

    def another_app(bolo, app):
        checks = {}
        page.type("mine ")
        bolo.start(FINAL)
        speak(bolo, checks)
        app("a")
        time.sleep(2)
        frames = lab.overlays(bolo)
        checks["nothing is left over the page"] = len(frames) <= 1
        checks["the words follow the keyboard"] = bolo.place()["at"] == "cursor"
        bolo.stop()
        outcome = bolo.finish()
        checks["the final text is in the window with the keyboard"] = app("dump")["a"] == FINAL
        checks["the page is as it was"] = page.text() == "mine"
        return outcome, checks

    def another_app_after_the_stop(bolo, app):
        checks = {}
        page.type("mine ")
        bolo.start(FINAL)
        speak(bolo, checks)
        bolo.stop()
        time.sleep(0.2)
        app("a")
        outcome = bolo.finish()
        checks["nothing is pasted anywhere"] = page.text() == "mine" and app("dump")["a"] == ""
        checks["the text is on the clipboard"] = app("clip")["clip"] == FINAL
        checks["nothing is drawn any more"] = not lab.overlays(bolo)
        return outcome, checks

    def resized(bolo, app):
        checks = {}
        page.type("Hello ")
        bolo.start(FINAL)
        speak(bolo, checks)
        x, y, w, h = map(int, do("frame", lab.pid).split())
        do("frame", lab.pid, x + 40, y + 30, w - 90, h)
        time.sleep(1.5)
        checks["the window moved"] = do("frame", lab.pid) != f"{x} {y} {w} {h}"
        checks["the words move with the window"] = near(bolo.place(), page.caret()) and len(lab.overlays(bolo)) == 1
        do("frame", lab.pid, x, y, w, h)
        time.sleep(1)
        return leave(), checks

    def full_screen(bolo, app):
        checks = {}
        page.type("Hello ")
        do("fullscreen", lab.pid, 1)
        time.sleep(2.5)
        try:
            bolo.start(FINAL)
            speak(bolo, checks, name="full-screen")
            return finish(bolo, checks, f"Hello {FINAL}"), checks
        finally:
            do("fullscreen", lab.pid, 0)
            time.sleep(2.5)

    def password(bolo, app):
        checks = {}
        page.js("(() => { const i = document.createElement('input'); i.type = 'password'; i.id = 'bolo-secret';"
                " i.style.cssText = 'position:fixed;left:20px;top:60px;width:300px;z-index:9999'; document.body.append(i); i.focus() })()")
        time.sleep(0.5)
        bolo.start(FINAL)
        time.sleep(1)
        bolo.say(SAID)
        time.sleep(0.6)
        checks["the words are in the pill"] = bolo.place()["at"] == "pill" and not lab.overlays(bolo)
        page.js("document.getElementById('bolo-secret').remove()")
        return leave(), checks

    def late(bolo, app):
        """The page says where the cursor is only after the first words."""
        checks = {}
        # Switched here, not left to how long the app takes to begin: that is 2 s
        # after Bolo asks, and a busy Mac needs as long to reach this line.
        switch = "AXManualAccessibility" if lab.args.launch else "AXEnhancedUserInterface"
        do("support", lab.pid, 0, switch)
        time.sleep(1)
        bolo.start(FINAL)
        time.sleep(0.15)
        if lab.args.launch and bolo.place()["at"] == "cursor":
            print("  --    a cursor found too late: not tested, another program keeps this app's support on")
            return leave(), checks
        bolo.say("so")
        checks["the words start in the pill"] = not bolo.until("cursor", 0.5)
        do("support", lab.pid, 1, switch)
        time.sleep(3)
        bolo.say(SAID)
        time.sleep(0.6)
        checks["and stay there"] = bolo.place()["at"] == "pill" and not lab.overlays(bolo)
        return leave(), checks

    return {
        "an empty field": (empty, {}),
        "after a link": (after_link, {}),
        "a link pasted while speaking": (link_while_speaking, {"keys": True}),
        "a key and then a paste": (key_then_paste, {"keys": True}),
        "a paste while Bolo is processing": (paste_while_processing, {"keys": True}),
        "a paste into a busy page": (busy_page, {}),
        "a quit during a paste": (ends_during_a_paste(lambda bolo: bolo.command("quit")), {}),
        "a SIGTERM during a paste": (ends_during_a_paste(lambda bolo: bolo.proc.terminate()), {}),
        "text after the cursor": (text_after, {}),
        "a selection": (selection, {}),
        "more words than fit": (long_and_wrapped, {}),
        "Hindi": (hindi, {}),
        "a new empty line": (new_line, {}),
        "a zoomed page": (zoomed, {}),
        "a click elsewhere": (click_elsewhere, {}),
        "typing and Escape": (type_and_escape, {"keys": True}),
        "scrolling": (scrolled_away, {}),
        "another app while speaking": (another_app, {}),
        "another app after the stop": (another_app_after_the_stop, {}),
        "moving and resizing the window": (resized, {}),
        "full screen": (full_screen, {}),
        "a password field": (password, {}),
        "a cursor found too late": (late, {}),
    }


def test_guards(lab):
    """The guards against a real window switch and a real key press, with harmless victims."""
    user = lab.guard("input-guard")
    first, second = Scratch(lab.window, "windows"), Scratch(lab.window, "windows")
    checks = {}
    try:
        first("a")
        time.sleep(0.5)
        victim = subprocess.Popen(["sleep", "60"])
        guard = lab.guard("front-guard", victim.pid, first.proc.pid, stops=False)
        time.sleep(0.5)
        checks["nothing happens while its own window is in front"] = victim.poll() is None
        switched = time.monotonic()
        second("a")
        try:
            victim.wait(3)
            checks[f"a window switch kills the process ({(time.monotonic() - switched) * 1000:.0f} ms)"] = True
        except subprocess.TimeoutExpired:
            victim.kill()
            checks["a window switch kills the process"] = False
        guard.kill()

        # The same code the scratch Bolo runs: a press while a window that is not allowed is in front.
        press = os.path.join(lab.dir, "press")
        subprocess.run(["clang", "-x", "c", "-", "-framework", "ApplicationServices", "-o", press], check=True, text=True,
                       input="#include <ApplicationServices/ApplicationServices.h>\nint main(void) { for (int d = 1; d >= 0; d--) {"
                       "CGEventRef e = CGEventCreateKeyboardEvent(0, 0, d); CGEventSetFlags(e, 0);"  # an "a", also with Caps Lock on
                       " CGEventPost(kCGHIDEventTap, e); usleep(20000); } }")
        for allowed, want in ((first, ""), (second, "a")):
            env = dict(os.environ, DYLD_INSERT_LIBRARIES=lab.only_here, BOLO_E2E_PIDS=str(allowed.proc.pid))
            subprocess.run([press], env=env, stderr=subprocess.DEVNULL)
            time.sleep(0.4)
            checks["a key press reaches its own window" if want else "a key press for another window is dropped"] = (
                second("dump")["a"] == want and first("dump")["a"] == "")

        user.kill()
        guard = lab.guard("input-guard", stops=False)
        subprocess.run([press], env=dict(os.environ, DYLD_INSERT_LIBRARIES=lab.only_here, BOLO_E2E_PIDS=str(second.proc.pid)))
        time.sleep(0.3)
        checks["its own key press does not count as the user"] = guard.poll() is None
        lab.do("stray")
        time.sleep(0.3)
        checks["any other key press does"] = guard.poll() is not None
    finally:
        first.close()
        second.close()
    return checks


def show(name, checks):
    for what, ok in checks.items():
        print(f"  {'ok  ' if ok else 'FAIL'}  {name}: {what}", flush=True)
    return sum(not ok for ok in checks.values())


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bolo", default="target/debug/bolo")
    ap.add_argument("--pill", default="target/bolo-pill")
    ap.add_argument("--launch", nargs="+", help="start this app instead of Chrome")
    ap.add_argument("--cdp", type=int, help="its remote debugging port")
    ap.add_argument("--field", default="#field", help="CSS selector of the text field")
    ap.add_argument("--guards", action="store_true", help="only test the guards")
    ap.add_argument("--only", help="run the cases whose name contains this")
    ap.add_argument("--skip", action="append", default=[], help="a case to leave out, by its full name; may be given again")
    ap.add_argument("--pictures", help="save pictures of the page and the words here (needs a pill that can be captured)")
    ap.add_argument("--logs", default="target/cursor-e2e", help="where the logs stay")
    ap.add_argument("--quiet", type=float, default=600, help="seconds the Mac must be unused before anything starts")
    args = ap.parse_args()
    if args.pictures:
        os.makedirs(args.pictures, exist_ok=True)
    failures = 0
    lab = Lab(args)
    keeper = None
    ours = {FINAL, LINK, LINK + " ", f"Hi team, Please look at {LINK} and tell me what you think."}
    try:
        wait_for_quiet(args.quiet, timeout=12 * 3600)
        if args.guards:
            sys.exit(1 if show("guards", test_guards(lab)) else 0)
        lab.guard("input-guard")
        keeper = Scratch(lab.window, "panel")
        keeper("save")
        lab.open()
        for name, (run, options) in cases(lab).items():
            if args.only and args.only not in name or name in args.skip:
                continue
            bolo = app = None
            checks, outcome = {}, {"kind": "error"}
            try:
                app = Scratch(lab.window, "windows")
                app("dump")
                time.sleep(0.7)  # it comes to the front when it starts
                lab.to_front()
                bolo = Bolo(args, lab, app, options.get("keys", False))
                lab.page.clear()
                time.sleep(3.5)  # the page begins to describe itself
                lab.to_front()
                outcome, checks = run(bolo, app)
            except (RuntimeError, OSError) as e:
                checks = {str(e).splitlines()[0]: False}
            finally:
                if bolo:
                    bolo.close(name)
                if app:
                    app.close()
            failures += show(name, checks)
            print(f"        outcome: {outcome['kind']}", flush=True)
            lab.page.clear()
    except KeyboardInterrupt:
        print(f"stopped: {lab.stopped or 'interrupted'}", flush=True)
    finally:
        if keeper:
            # What the user copied meanwhile is not to be replaced.
            if keeper("clip").get("clip") in ours:
                keeper("restore")
            keeper.close()
        lab.close()
    sys.exit(3 if lab.stopped else 1 if failures else 0)


if __name__ == "__main__":
    main()
