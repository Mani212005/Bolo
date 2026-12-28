#!/usr/bin/env python3
"""End-to-end check that a dictation is pasted only where the user was speaking (macOS).

Not run by `cargo test`. It starts a private daemon (its own HOME under /tmp, its own config
and socket, hotkeys off, no banners, sounds or pill) and two scratch apps, then dictates into
scratch window A and moves the keyboard while the speech engine is still working:

  * A keeps the keyboard: the text is pasted into A and the clipboard is given back, whether
    the user had copied text or a picture;
  * window B of the same app, a panel over it (like Spotlight) or another app gets it: nothing
    is pasted anywhere, and the text waits on the clipboard;
  * B gets it between two pieces of a split paste: the rest is not pasted into B;
  * macOS has not granted Accessibility (`no_permission.c`): the daemon says so instead of
    reporting success, and the text waits on the clipboard.

No microphone is used: the daemon hears a made-up hum (`test_sound.c`), and the check refuses
to start a recording without it. The speech engine is a stand-in that answers with synthetic
text after a pause.

The scratch apps take the keyboard for a few seconds per case, so each case waits until nobody
has used the Mac for a while and is repeated if someone does. The clipboard is saved first and
restored at the end. With --stub-paste nothing is pasted for real: Cmd+V is only counted, which
is the way to run a build that may paste into the wrong window.

    cargo build && python3 scripts/focus-e2e/focus_e2e.py [--bolo target/debug/bolo] [--stub-paste]
"""
import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
TEXT = "This is a synthetic dictation for the scratch window."
LONG = " ".join(f"Synthetic sentence number {n} for the split paste." for n in range(1, 60))
OWN_CLIP = "what the user had copied"

STT_STUB = """#!/usr/bin/env python3
import base64, json, os, sys, time
home = os.environ["HOME"]
for line in sys.stdin:
    time.sleep(1.5)
    request = json.loads(line)
    sound = base64.b64decode(request["wav"]) if "/" != request["wav"][0] else open(request["wav"], "rb").read()
    text = open(home + "/stt-next.txt").read() if sound[:4] == b"RIFF" and len(sound) > 8000 else ""
    print(json.dumps({"text": text, "latency_ms": 1}), flush=True)
"""
OSASCRIPT_STUB = """#!/bin/sh
case "$*" in
  *keystroke*) echo pasted >> "$HOME/chords.txt"; exit 0 ;;
esac
exec /usr/bin/osascript "$@"
"""


def write_exec(path, body):
    with open(path, "w") as f:
        f.write(body)
    os.chmod(path, 0o755)


def idle_seconds():
    out = subprocess.run(["ioreg", "-c", "IOHIDSystem", "-d", "4"], capture_output=True, text=True).stdout
    return int(re.search(r'"HIDIdleTime" = (\d+)', out).group(1)) / 1e9


def wait_for_quiet(seconds, timeout=3600):
    end = time.monotonic() + timeout
    while idle_seconds() < seconds:
        if time.monotonic() > end:
            sys.exit("The Mac stayed in use; nothing was tested")
        time.sleep(0.5)


class Scratch:
    def __init__(self, binary, mode):
        self.proc = subprocess.Popen(
            [binary, mode], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
        )

    def __call__(self, command):
        self.proc.stdin.write(command + "\n")
        self.proc.stdin.flush()
        return json.loads(self.proc.stdout.readline())

    def close(self):
        self.proc.stdin.close()
        self.proc.wait()


class StreamingClient:
    def connect(self, command):
        c = socket.socket(socket.AF_UNIX)
        c.connect(self.sock)
        c.sendall((command + "\n").encode())
        return c

    def connects(self):
        try:
            self.connect("status").close()
            return True
        except OSError:
            return False

    def command(self, command):
        with self.connect(command) as c:
            return c.makefile().readline().strip()


class Daemon(StreamingClient):
    def __init__(self, bolo, stub_paste=False, insert_library=None):
        self.home = tempfile.mkdtemp(prefix="bfe-", dir="/tmp")  # short: unix socket path limit
        conf = os.path.join(self.home, ".config", "bolo")
        venv = os.path.join(self.home, ".local", "share", "bolo", "fw-venv", "bin")
        bin_dir = os.path.join(self.home, "bin")
        work = os.path.join(self.home, "work")
        for path in (conf, venv, bin_dir, work):
            os.makedirs(path)
        write_exec(os.path.join(venv, "python"), STT_STUB)
        self.bolo = shutil.copy(bolo, os.path.join(bin_dir, "bolo"))
        self.sock = os.path.join(conf, "bolo.sock")
        env = dict(os.environ, HOME=self.home, BOLO_NO_HOTKEYS="1")
        for key in ("GROQ_API_KEY", "OPENROUTER_API_KEY", "TYPESAFE_API_KEY"):
            env.pop(key, None)
        if stub_paste:
            write_exec(os.path.join(bin_dir, "osascript"), OSASCRIPT_STUB)
            env["PATH"] = bin_dir + ":" + env["PATH"]
        if insert_library:
            env["DYLD_INSERT_LIBRARIES"] = insert_library

        extra = self.prepare(bin_dir, venv, env)
        sound = os.path.join(bin_dir, "test_sound.dylib")
        subprocess.run(["clang", "-dynamiclib", "-framework", "AudioToolbox", "-framework", "CoreAudio",
                        "-framework", "CoreFoundation", os.path.join(HERE, "test_sound.c"), "-o", sound],
                       check=True)
        env["DYLD_INSERT_LIBRARIES"] = ":".join(filter(None, (env.get("DYLD_INSERT_LIBRARIES"), sound)))

        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        with open(os.path.join(HERE, "..", "..", "config.toml")) as f:
            cfg = f.read()
        for pattern, value in (
            (r'^provider = "[\w-]+"', 'provider = "faster-whisper"'),
            (r"^notifications = true", "notifications = false"),
            (r"^sounds = true", "sounds = false"),
            (r"^speech_threshold = [0-9.]+", "speech_threshold = 0.0"),
            (r'^style = "\w+"', 'style = "hidden"'),
            (r"^port = \d+", f"port = {port}"),
            (r"(?s)(\[vision\]\n.*?)enabled = true", r"\1enabled = false"),
            *extra,
        ):
            cfg = re.sub(pattern, value, cfg, count=1, flags=re.M)
        # The scratch app counts as a terminal for the long dictation only: a short one is
        # a single paste either way.
        cfg = re.sub(r"(?ms)^\[inject\.terminal\].*?(?=^\[|\Z)", "", cfg)
        cfg += '\n[inject.terminal]\nextra_apps = ["scratch_window"]\nsettle_ms = 700\n'
        path = os.path.join(conf, "config.toml")
        with open(path, "w") as f:
            f.write(cfg)
        self.log_path = os.path.join(self.home, "daemon.log")
        with open(self.log_path, "w") as log:
            self.proc = subprocess.Popen(
                [self.bolo, "daemon", "--config", path], cwd=work, env=env, stdout=log, stderr=log
            )
        self.events = []
        self.heard = 0
        self.wait(self.connects, 30, "the daemon to start")
        if "[test-sound]" not in self.log():
            self.proc.kill()
            sys.exit("The daemon would use the real microphone; nothing was tested")
        self.stream = self.connect("subscribe")
        threading.Thread(target=self.read_events, daemon=True).start()

    def prepare(self, bin_dir, venv, env):
        """For checks that need more: puts it in place and returns further config changes."""
        return []

    def read_events(self):
        for line in self.stream.makefile():
            event = json.loads(line)
            if event["type"] == "level":
                self.heard += 1
            else:
                event["received_us"] = time.time_ns() // 1000
                self.events.append(event)

    def log(self):
        with open(self.log_path) as f:
            return f.read()

    def wait(self, ready, timeout, what):
        end = time.time() + timeout
        while not ready():
            if time.time() > end:
                raise RuntimeError(f"timed out waiting for {what}\n{self.log()[-3000:]}")
            time.sleep(0.02)

    def saw(self, **want):
        return any(want.items() <= event.items() for event in self.events)

    def stop(self):
        """Presses until Bolo answers: within 0.8 s of the start it ignores a press,
        as a double tap, and says nothing. Any answer ends this, also "busy": one
        press more could start the next recording."""
        self.wait(lambda: self.command("toggle"), 10, "Bolo to take the press")

    def dictate(self, text, while_transcribing=lambda: None, while_pasting=None):
        """One dictation. Returns (outcome event, number of stubbed Cmd+V presses)."""
        with open(os.path.join(self.home, "stt-next.txt"), "w") as f:
            f.write(text)
        chords = os.path.join(self.home, "chords.txt")
        open(chords, "w").close()
        self.events.clear()
        captures = self.log().count("capture_ms=")
        self.command("toggle")
        self.wait(lambda: self.log().count("capture_ms=") > captures, 10, "the recording to start")
        # Without any sound in it, the recording ends as "no speech".
        heard = self.heard
        self.wait(lambda: self.heard > heard + 20, 10, "the test sound")
        self.stop()
        self.wait(lambda: self.saw(phase="processing"), 10, "the recording to stop")
        time.sleep(0.2)
        while_transcribing()
        if while_pasting:
            while_pasting(self)
        self.wait(lambda: self.saw(type="outcome"), 40, "an outcome")
        with open(chords) as f:
            presses = len(f.readlines())
        time.sleep(0.6)  # the paste lands and the clipboard is given back
        return next(e for e in self.events if e["type"] == "outcome"), presses

    def close(self):
        try:
            self.command("quit")
        except OSError:
            pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        shutil.rmtree(self.home, ignore_errors=True)


class FullDisk(Daemon):
    """Its data folder is a small disk image, so filling that touches nothing else."""

    def prepare(self, bin_dir, venv, env):
        self.data = os.path.join(self.home, ".local", "share", "bolo")
        image = os.path.join(self.home, "disk.dmg")
        aside = os.path.join(self.home, "aside")
        shutil.move(self.data, aside)
        os.makedirs(self.data)
        subprocess.run(["hdiutil", "create", "-quiet", "-size", "4m", "-fs", "HFS+", "-volname", "bolo-full", image], check=True)
        subprocess.run(["hdiutil", "attach", "-quiet", "-nobrowse", "-mountpoint", self.data, image], check=True)
        shutil.copytree(aside, self.data, dirs_exist_ok=True)
        return []

    def fill(self):
        if not os.path.ismount(self.data):
            raise RuntimeError("the small disk is not there")
        self.wait(lambda: "[fw] sidecar started" in self.log(), 30, "the speech engine to start")
        with open(os.path.join(self.data, "filler"), "wb", buffering=0) as f:
            for size in (65536, 512):
                try:
                    while f.write(b"x" * size):
                        pass
                except OSError:
                    pass
        return os.statvfs(self.data).f_bavail

    def close(self):
        try:
            self.command("quit")
            self.proc.wait(timeout=5)
        except (OSError, subprocess.TimeoutExpired):
            self.proc.kill()
        subprocess.run(["hdiutil", "detach", "-quiet", "-force", self.data])
        super().close()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bolo", default="target/debug/bolo")
    ap.add_argument("--stub-paste", action="store_true", help="count Cmd+V instead of pressing it")
    ap.add_argument("--quiet", type=float, default=30, help="seconds the Mac must be unused")
    args = ap.parse_args()

    build = tempfile.mkdtemp(prefix="bolo-focus-")
    scratch_bin = os.path.join(build, "scratch_window")
    no_permission = os.path.join(build, "no_permission.dylib")
    subprocess.run(["clang", "-fobjc-arc", "-Wno-deprecated-declarations", "-framework", "AppKit",
                    os.path.join(HERE, "scratch_window.m"), "-o", scratch_bin], check=True)
    subprocess.run(["clang", "-dynamiclib", "-framework", "ApplicationServices",
                    os.path.join(HERE, "no_permission.c"), "-o", no_permission], check=True)

    failures = []

    def show(event):
        return " ".join(str(event[k]) for k in ("kind", "detail") if event.get(k))

    def case(name, run, permission=True, kind=Daemon):
        """Runs `run(daemon, app, other, panel)` with A focused; it returns a dict of checks."""
        for attempts_left in reversed(range(5)):
            wait_for_quiet(args.quiet)
            started = time.monotonic()
            daemon = app = other = panel = None
            touched = False
            try:
                # Without permission every key press is dropped, so nothing needs a stub.
                daemon = (kind(args.bolo, args.stub_paste) if permission
                          else Daemon(args.bolo, insert_library=no_permission))
                app, other, panel = (Scratch(scratch_bin, m) for m in ("windows", "windows", "panel"))
                app("save")
                subprocess.run(["pbcopy"], input=OWN_CLIP, text=True, check=True)
                app("a")
                time.sleep(0.5)
                outcome, presses, checks = run(daemon, app, other, panel)
            finally:
                # Someone using the Mac could have moved the keyboard. (Bolo's own Cmd+V
                # counts as input too, so a real failure may be tried a few times.)
                touched = idle_seconds() < time.monotonic() - started - 0.5
                if app:
                    app("restore")
                for part in (panel, other, app, daemon):
                    if part:
                        part.close()
            if touched and attempts_left and not all(checks.values()):
                print(f"  retry {name}: the Mac was used meanwhile", flush=True)
                continue
            for what, ok in checks.items():
                print(f"  {'ok  ' if ok else 'FAIL'}  {name}: {what}", flush=True)
                if not ok:
                    failures.append(f"{name}: {what}")
            pressed = f", Cmd+V pressed {presses}x" if args.stub_paste else ""
            print(f"        outcome: {show(outcome)}{pressed}", flush=True)
            return

    def stays(daemon, app, other, panel, picture=False):
        copied = app("picture" if picture else "clip")
        outcome, presses = daemon.dictate(TEXT)
        fields, clip = app("dump"), app("clip")
        return outcome, presses, {
            "pasted into A": presses == 1 if args.stub_paste else fields["a"] == TEXT,
            "B is untouched": fields["b"] == "",
            "reported as pasted": outcome["kind"] == "done",
            "something was copied before": bool(copied["picture"] if picture else copied["clip"]),
            "the user's clipboard is back": clip == copied,
        }

    def stays_with_picture(*scratch):
        return stays(*scratch, picture=True)

    def moves(move):
        def run(daemon, app, other, panel):
            outcome, presses = daemon.dictate(TEXT, lambda: move(app, other, panel))
            fields = [w("dump") for w in (app, other, panel)]
            return outcome, presses, {
                "nothing is pasted": presses == 0 and not any(f["a"] or f["b"] for f in fields),
                "reported as copied": outcome.get("detail") in ("focus-changed", "window-unknown"),
                "the text is on the clipboard": app("clip")["clip"] == TEXT,
            }
        return run

    def mid_paste(daemon, app, other, panel):
        def after_first_piece(d):
            if args.stub_paste:
                path = os.path.join(d.home, "chords.txt")
                d.wait(lambda: os.path.getsize(path) > 0, 20, "the first piece")
            else:
                d.wait(lambda: app("dump")["a"], 20, "the first piece")
            app("b")

        outcome, presses = daemon.dictate(LONG, while_pasting=after_first_piece)
        fields = app("dump")
        return outcome, presses, {
            "no piece lands in B": presses == 1 if args.stub_paste else fields["b"] == "",
            "the first piece is in A": args.stub_paste or 0 < len(fields["a"]) < len(LONG),
            "reported as copied": outcome.get("detail") == "focus-changed",
            # Bolo adds paragraph breaks to a long dictation.
            "the whole text is on the clipboard": app("clip")["clip"].split() == LONG.split(),
        }

    def no_accessibility(daemon, app, other, panel):
        outcome, presses = daemon.dictate(TEXT)
        return outcome, presses, {
            "reported as not permitted": outcome.get("detail") == "no-permission",
            "the text is on the clipboard": app("clip")["clip"] == TEXT,
        }

    def full_disk(daemon, app, other, panel):
        room = daemon.fill()
        outcome, presses = daemon.dictate(TEXT)
        return outcome, presses, {
            "no room was left": room == 0,
            "the words are pasted": presses == 1 if args.stub_paste else app("dump")["a"] == TEXT,
            "reported as pasted": outcome["kind"] == "done",
            "no sound is left in a temporary file": not any(
                name.endswith(".wav") for _, _, names in os.walk(os.path.join(daemon.data, "tmp")) for name in names),
        }

    try:
        case("the window keeps the keyboard", stays)
        case("the user had copied a picture", stays_with_picture)
        case("another window of the same app", moves(lambda app, other, panel: app("b")))
        case("a panel over the app", moves(lambda app, other, panel: panel("panel")))
        case("another app", moves(lambda app, other, panel: other("a")))
        case("another window between two pieces", mid_paste)
        case("the disk is full", full_disk, kind=FullDisk)
        case("Accessibility not granted", no_accessibility, permission=False)
    finally:
        shutil.rmtree(build, ignore_errors=True)
    print(f"\n{len(failures)} check(s) failed" if failures else "\nall checks passed")
    sys.exit(bool(failures))


if __name__ == "__main__":
    main()
