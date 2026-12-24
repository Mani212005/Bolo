#!/usr/bin/env python3
"""The whole live words loop on a real Mac: speaker, microphone, pill, paste.

Plays a sentence through the speakers while a scratch Bolo records with the microphone and a
new TextEdit window has the keyboard. Checks that:

  * the words show up in the event stream while the sentence is still being spoken,
  * nothing is typed into the document before the final text,
  * the final text is pasted exactly once, and history holds it and not the live words.

It has a scratch HOME and socket and never touches an installed Bolo. The volume is put
back, and Bolo itself puts the clipboard back. It waits until the Mac is unused. The daemon has no API keys and no
network, so everything runs on this Mac. The first run makes macOS ask for Speech Recognition for
"Bolo Live Words"; somebody has to answer that.

    cargo build
    swiftc -O src/ui/BoloPill.swift -o target/bolo-pill -framework Cocoa -framework QuartzCore
    scripts/build-live.sh target
    python3 scripts/live-e2e/live_e2e.py --bolo target/debug/bolo --pill target/bolo-pill \\
        --live "target/Bolo Live Words.app"

--record demo.mov records the TextEdit window. The pill hides itself from screen recordings, so
that needs a pill built with `panel.sharingType = .readOnly`.
--play private.wav plays a recording in place of the sentence: only numbers are printed then, and
--record is refused.
"""

import argparse
import difflib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "focus-e2e"))
sys.dont_write_bytecode = True
from focus_e2e import idle_seconds, wait_for_quiet  # noqa: E402

SENTENCE = (
    "Please open the project board and move the login task to review. Then write a short note for "
    "the team that explains why the release moved to Thursday, and ask Sam to check the payment "
    "page on a phone before lunch."
)
failures = 0


def check(ok, what):
    global failures
    print(("  ok    " if ok else "  FAIL  ") + what, flush=True)
    failures += not ok


def out(*command):
    return subprocess.run(command, capture_output=True, text=True).stdout


def wait(ready, timeout, what):
    end = time.monotonic() + timeout
    while not ready():
        if time.monotonic() > end:
            raise RuntimeError(f"timed out waiting for {what}")
        time.sleep(0.02)


def words(text):
    return re.findall(r"\w+", text.lower())


class Bolo:
    def __init__(self, args, position):
        self.home = tempfile.mkdtemp(prefix="ble-", dir="/tmp")  # short: unix socket path limit
        conf = os.path.join(self.home, ".config", "bolo")
        data = os.path.join(self.home, ".local", "share", "bolo")
        bin_dir = os.path.join(self.home, "bin")
        work = os.path.join(self.home, "work")
        for path in (conf, os.path.join(data, "models"), bin_dir, work):
            os.makedirs(path)
        bolo = shutil.copy(args.bolo, os.path.join(bin_dir, "bolo"))
        shutil.copy(args.pill, os.path.join(bin_dir, "bolo-pill"))
        if args.live:
            shutil.copytree(args.live, os.path.join(bin_dir, "Bolo Live Words.app"))
        model = f"ggml-{args.model}.bin"
        os.symlink(
            os.path.join(os.path.expanduser("~/.local/share/bolo/models"), model),
            os.path.join(data, "models", model),
        )
        display, fx, fy = position
        with open(os.path.join(data, "pill.json"), "w") as f:
            json.dump({"displays": {display: {"fx": float(fx), "fy": float(fy)}}}, f)
        self.history = os.path.join(data, "history.jsonl")
        self.sock = os.path.join(conf, "bolo.sock")
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        with open(os.path.join(HERE, "..", "..", "config.toml")) as f:
            cfg = f.read()
        for pattern, value in (
            (r'^provider = "[\w-]+"', 'provider = "whisper"'),
            (r'(?s)(\[stt.whisper\]\n.*?)^model = "[^"]+"', rf'\1model = "{args.model}"'),
            (r"(?s)(\[formatting.jev\]\n.*?)^enabled = true", r"\1enabled = false"),
            (r"(?s)(\[vision\]\n.*?)^enabled = true", r"\1enabled = false"),
            (r"^notifications = true", "notifications = false"),
            (r"^sounds = true", "sounds = false"),
            (r'^style = "\w+"', f'style = "{args.style}"'),
            (r"^live_words = true", f"live_words = {str(bool(args.live)).lower()}"),
            (r"^port = \d+", f"port = {port}"),
        ):
            cfg, n = re.subn(pattern, value, cfg, count=1, flags=re.M)
            assert n == 1, pattern
        path = os.path.join(conf, "config.toml")
        with open(path, "w") as f:
            f.write(cfg)
        env = dict(os.environ, HOME=self.home, BOLO_NO_HOTKEYS="1")
        for key in ("GROQ_API_KEY", "OPENROUTER_API_KEY", "TYPESAFE_API_KEY"):
            env.pop(key, None)
        for key in ("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"):
            env[key] = env[key.lower()] = "http://127.0.0.1:9"
        self.log_path = os.path.join(self.home, "daemon.log")
        with open(self.log_path, "w") as log:
            self.proc = subprocess.Popen(
                [bolo, "daemon", "--config", path], cwd=work, env=env, stdout=log, stderr=log
            )
        self.events = []
        wait(self.answers, 60, "the daemon to start")
        self.stream = self.connect("subscribe")
        threading.Thread(target=self.read_events, daemon=True).start()

    def connect(self, command):
        c = socket.socket(socket.AF_UNIX)
        c.connect(self.sock)
        c.sendall((command + "\n").encode())
        return c

    def answers(self):
        try:
            self.connect("status").close()
            return True
        except OSError:
            return False

    def command(self, command):
        with self.connect(command) as c:
            return c.makefile().readline().strip()

    def read_events(self):
        for line in self.stream.makefile():
            self.events.append((time.monotonic(), json.loads(line)))

    def seen(self, **want):
        return [(t, e) for t, e in self.events if want.items() <= e.items()]

    def log(self):
        with open(self.log_path) as f:
            return f.read()

    def close(self):
        try:
            self.command("quit")
            self.proc.wait(10)
        except (OSError, subprocess.TimeoutExpired):
            self.proc.kill()
        shutil.rmtree(self.home, ignore_errors=True)


def memory_mb(name):
    lines = out("ps", "-Ao", "rss=,comm=").splitlines()
    return sum(int(line.split(None, 1)[0]) for line in lines if name in line) / 1024


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bolo", default="target/debug/bolo")
    ap.add_argument("--pill", default="target/bolo-pill")
    ap.add_argument("--live", help="Bolo Live Words.app; without it there are no live words")
    ap.add_argument("--model", default="small.en", help="a local model that is already installed")
    ap.add_argument("--style", default="small", choices=["small", "large"])
    ap.add_argument("--voice", default="Samantha")
    ap.add_argument("--volume", type=int, default=35)
    ap.add_argument("--play", help="a WAV to play instead of the sentence; prints only numbers")
    ap.add_argument("--record", help="record the TextEdit window to this .mov")
    ap.add_argument("--quiet", type=float, default=30, help="seconds the Mac must be unused")
    args = ap.parse_args()
    if args.play and args.record:
        sys.exit("a recording that is played is private: it is never put in a video")

    scratch = tempfile.mkdtemp(prefix="ble-doc-", dir="/tmp")
    tool = os.path.join(scratch, "textedit")
    subprocess.run(["swiftc", "-O", os.path.join(HERE, "textedit.swift"), "-o", tool], check=True)
    sound = args.play
    if not sound:
        sound = os.path.join(scratch, "sentence.aiff")
        subprocess.run(["say", "-v", args.voice, "-o", sound, SENTENCE], check=True)
    name = f"bolo-live-{os.getpid()}.txt"
    document = os.path.join(scratch, name)
    open(document, "w").close()
    volume = re.search(r"output volume:(\d+).*output muted:(\w+)", out("osascript", "-e", "get volume settings"))
    was_open = bool(out("pgrep", "-x", "TextEdit").strip())
    front = None
    bolo = camera = None
    used = True
    try:
        wait_for_quiet(args.quiet)
        front = out(tool, "front").strip()
        subprocess.run(["open", "-a", "TextEdit", document], check=True)
        wait(lambda: "no window" not in out(tool, "place", name), 20, "the TextEdit window")
        x, y, w, h, *position = out(tool, "place", name).split()
        bolo = Bolo(args, position)
        time.sleep(4)  # the pill appears, and the model loads
        wait_for_quiet(min(args.quiet, 5))
        out(tool, "place", name)
        wait(lambda: out(tool, "front") == out("pgrep", "-x", "TextEdit"), 5, "TextEdit to get the keyboard")
        subprocess.run(["osascript", "-e", f"set volume output volume {args.volume} without output muted"])
        if args.record:
            camera = subprocess.Popen(
                ["screencapture", "-v", "-x", f"-R{x},{y},{w},{h}", args.record]
            )
            time.sleep(1.5)
        bolo.command("toggle")
        wait(lambda: bolo.seen(type="level"), 10, "sound from the microphone")
        time.sleep(0.4)
        quiet_from, began = idle_seconds(), time.monotonic()
        player = subprocess.Popen(["afplay", sound])
        helper = 0
        while player.poll() is None:
            if idle_seconds() < quiet_from:
                player.kill()
                raise RuntimeError("the Mac was used: stopped at once")
            helper = max(helper, memory_mb("bolo-live") + memory_mb("localspeechrecognition"))
            time.sleep(0.2)
        ended = time.monotonic()
        time.sleep(0.7)
        before = out(tool, "read", name)
        # Read before Bolo presses Cmd+V, which counts as use.
        used = idle_seconds() < quiet_from
        bolo.command("toggle")
        stopped = time.monotonic()
        wait(lambda: bolo.seen(type="outcome"), 90, "an outcome")
        done, outcome = bolo.seen(type="outcome")[0]
        time.sleep(1.5)
        after = out(tool, "read", name)
        used = used or out(tool, "front") != out("pgrep", "-x", "TextEdit")
        shown = [(t, e["text"]) for t, e in bolo.seen(type="words")]
        with open(bolo.history) as f:
            history = [json.loads(line)["text"] for line in f]

        check(outcome["kind"] == "done", f"the dictation ends well ({outcome['kind']} {outcome['detail']})")
        check(before == "", "nothing is typed into the document while speaking")
        check(len(history) == 1 and words(after) == words(history[0]), "the final text is there once, as in the history")
        if args.live:
            check(bool(shown) and shown[0][0] < ended, "words show while the sentence is still spoken")
            check(all(t < stopped + 0.2 for t, _ in shown), "no word changes after the recording stopped")
        said = words(history[0]) if history else []
        live = words(shown[-1][1]) if shown else []
        close = difflib.SequenceMatcher(None, live, said, autojunk=False).ratio()
        print(f"        first words {shown[0][0] - began:.2f} s after the sound started" if shown else "        no live words")
        print(f"        {len(shown)} changes, {len(live)} live words, {len(said)} final words, {close:.0%} the same")
        print(f"        final text pasted {done - stopped:.2f} s after the stop; live words used {helper:.0f} MB")
        if not args.play:
            print(f"        live:  {shown[-1][1] if shown else ''}\n        final: {history[0] if history else ''}")
    finally:
        muted = "with" if volume.group(2) == "true" else "without"
        subprocess.run(["osascript", "-e", f"set volume output volume {volume.group(1)} {muted} output muted"])
        if camera:
            time.sleep(1)
            camera.send_signal(signal.SIGINT)  # it finishes the file
            try:
                camera.wait(30)
            except subprocess.TimeoutExpired:
                camera.kill()
            if used and os.path.exists(args.record):
                os.remove(args.record)  # it may show the user's own windows
                print("        the Mac was used meanwhile: the video is deleted, run it again")
        if bolo:
            if failures:
                log = [line for line in bolo.log().splitlines() if "[live]" in line or "[bolo-live]" in line or "[pill]" in line]
                print("\n".join(log) or "no live words lines in the log")
                print("phases:", [e["phase"] for _, e in bolo.seen(type="phase")])
            bolo.close()
        if was_open:
            out(tool, "close", name)
        else:
            subprocess.run(["pkill", "-x", "TextEdit"])
        if front:
            out(tool, "give", front)
        shutil.rmtree(scratch, ignore_errors=True)
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
