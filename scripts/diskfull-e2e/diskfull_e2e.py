#!/usr/bin/env python3
"""Bolo on a full disk, end to end, as a user hits it.

Runs the real daemon with its data dir (~/.local/share/bolo) on a tiny tmpfs, fills
the disk with filler files, dictates, frees space and dictates again, then checks what
a user must be able to count on: the text still reaches the paste, the history is
never corrupted, no recording is left cut off under its final name, words the disk
refused go to History once there is space, and the user is told.

Everything is synthetic and private. The tmpfs is mounted inside an unprivileged user
and mount namespace (no root, no docker; nothing outside a scratch HOME is written).
The microphone is a private PulseAudio null sink fed a generated speech-like tone; the
faster-whisper sidecar is a stub that answers with a made-up sentence; wl-copy and
xclip are stubs that record the paste; notifications go to a stand-in notification
server on a private session bus. The real HOME, mic, history and desktop are never
touched.

    cargo build
    python3 scripts/diskfull-e2e/diskfull_e2e.py --bolo target/debug/bolo [SCENARIO...]

Scenarios (all by default): default, history, checkpoint, loop. `notice` keeps a
dashboard with the save notice up for a look (--hold seconds; touch the printed
file to free space and dictate again). Needs pulseaudio, paplay, dbus-run-session,
python3-dbus and python3-gi, and unprivileged user namespaces.
"""
import argparse
import json
import math
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
import wave

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

STT_STUB = r"""#!/usr/bin/env python3
# Stand-in faster-whisper sidecar: answers with $HOME/stt-next.txt, or with no
# words for a clip with (almost) no audio, as the real engine does.
import json, os, sys
home = os.environ["HOME"]
print("ready", file=sys.stderr, flush=True)
for line in sys.stdin:
    wav = json.loads(line).get("wav", "")
    size = os.path.getsize(wav) if os.path.exists(wav) else -1
    text = open(os.path.join(home, "stt-next.txt")).read() if size > 44 + 8000 else ""
    print(json.dumps({"text": text, "latency_ms": 1}), flush=True)
"""

CLIP_STUB = """#!/bin/sh
printf '%s\\n' "$(cat)" >> "$HOME/pasted.txt"
"""

NOTIFY_SERVER = r"""
import dbus, dbus.service, dbus.mainloop.glib, json, os
from gi.repository import GLib
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
name = dbus.service.BusName("org.freedesktop.Notifications", bus)
log = os.path.join(os.environ["HOME"], "notifications.jsonl")
class Server(dbus.service.Object):
    n = 0
    @dbus.service.method("org.freedesktop.Notifications", in_signature="susssasa{sv}i", out_signature="u")
    def Notify(self, app, replaces, icon, summary, body, actions, hints, timeout):
        Server.n += 1
        with open(log, "a") as f:
            f.write(json.dumps({"body": str(body)}) + "\n")
        return Server.n
    @dbus.service.method("org.freedesktop.Notifications", out_signature="as")
    def GetCapabilities(self):
        return ["body", "actions"]
    @dbus.service.method("org.freedesktop.Notifications", out_signature="ssss")
    def GetServerInformation(self):
        return ("stand-in", "bolo-e2e", "1", "1.2")
    @dbus.service.method("org.freedesktop.Notifications", in_signature="u")
    def CloseNotification(self, nid):
        pass
Server(bus, "/org/freedesktop/Notifications")
open(log + ".ready", "w").close()
GLib.MainLoop().run()
"""


def write_exec(path, body):
    with open(path, "w") as f:
        f.write(body)
    os.chmod(path, 0o755)


def speech_like_wav(path, seconds=30, sr=48000):
    frames = bytearray()
    for i in range(sr * seconds):
        t = i / sr
        env = 0.5 + 0.5 * math.sin(2 * math.pi * 3 * t)
        v = env * 0.3 * (math.sin(2 * math.pi * 180 * t) + 0.5 * math.sin(2 * math.pi * 720 * t)
                         + 0.3 * math.sin(2 * math.pi * 2400 * t))
        frames += struct.pack("<h", int(v * 20000))
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(sr)
        w.writeframes(bytes(frames))


class Rig:
    """A private desktop and a Bolo daemon whose data dir is the tiny disk."""

    def __init__(self, bolo, home):
        self.home = home
        self.conf = os.path.join(home, ".config", "bolo")
        os.makedirs(self.conf, exist_ok=True)
        self.data = os.path.join(home, ".local", "share", "bolo")
        self.sock = os.path.join(self.conf, "bolo.sock")
        self.run = os.path.join(home, "run")
        os.makedirs(self.run, mode=0o700, exist_ok=True)
        bin_dir = os.path.join(home, "bin")
        os.makedirs(bin_dir, exist_ok=True)
        self.bolo = shutil.copy(bolo, os.path.join(bin_dir, "bolo"))
        venv_bin = os.path.join(self.data, "fw-venv", "bin")
        os.makedirs(venv_bin)
        write_exec(os.path.join(venv_bin, "python"), STT_STUB)
        for tool in ("wl-copy", "xclip"):
            write_exec(os.path.join(bin_dir, tool), CLIP_STUB)
        self.say("")
        with open(os.path.join(home, ".asoundrc"), "w") as f:
            f.write("pcm.!default { type pulse }\nctl.!default { type pulse }\n")
        self.env = {
            "PATH": bin_dir + ":/usr/bin:/bin",
            "HOME": home,
            "XDG_RUNTIME_DIR": self.run,
            "PULSE_SERVER": f"unix:{self.run}/native",
            "DBUS_SESSION_BUS_ADDRESS": os.environ.get("DBUS_SESSION_BUS_ADDRESS", ""),
            "BOLO_NO_HOTKEYS": "1",
            "LANG": "C.UTF-8",
        }
        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        self.port = s.getsockname()[1]
        s.close()
        with open(os.path.join(ROOT, "config.toml")) as f:
            cfg = f.read()
        cfg = re.sub(r'(?m)^provider = "[\w-]+"', 'provider = "faster-whisper"', cfg, count=1)
        cfg = cfg.replace("sounds = true", "sounds = false")
        cfg = re.sub(r"(?m)^speech_threshold = [0-9.]+", "speech_threshold = 0.0", cfg)
        cfg = re.sub(r'(?m)^style = "\w+"', 'style = "hidden"', cfg)
        cfg = re.sub(r"(?m)^show_when_idle = \w+", "show_when_idle = false", cfg)
        cfg = re.sub(r"(?m)^port = \d+", f"port = {self.port}", cfg, count=1)
        cfg = re.sub(r'(?m)^method = "paste"', 'method = "clipboard"\nrestore_clipboard = false', cfg)
        cfg = re.sub(r"(?m)^enabled = true( +# capture screen)", r"enabled = false\1", cfg)
        cfg = re.sub(r"(?m)^enabled = true( +# ask Jev)", r"enabled = false\1", cfg)
        self.config_path = os.path.join(self.conf, "config.toml")
        with open(self.config_path, "w") as f:
            f.write(cfg)
        self.log_path = os.path.join(home, "daemon.log")
        self.proc = self.pulse = self.feeder = self.notifier = None
        self.fillers = 0

    # --- the private desktop --------------------------------------------------
    def start_desktop(self):
        ready = os.path.join(self.home, "notifications.jsonl.ready")
        self.notifier = subprocess.Popen([sys.executable, "-c", NOTIFY_SERVER], env=self.env)
        for _ in range(100):
            if os.path.exists(ready):
                break
            time.sleep(0.05)
        pa = os.path.join(self.home, "default.pa")
        with open(pa, "w") as f:
            f.write(f"load-module module-native-protocol-unix socket={self.run}/native auth-anonymous=1\n"
                    "load-module module-null-sink sink_name=synthetic rate=48000 channels=1\n"
                    "set-default-sink synthetic\nset-default-source synthetic.monitor\n")
        self.pulse = subprocess.Popen(
            ["pulseaudio", "-n", "-F", pa, "--daemonize=no", "--exit-idle-time=-1",
             "--use-pid-file=no", "--system=no"],
            env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(50):
            if os.path.exists(os.path.join(self.run, "native")):
                break
            time.sleep(0.1)
        wav = os.path.join(self.home, "speech.wav")
        speech_like_wav(wav)
        self.feeder = subprocess.Popen(
            ["sh", "-c", f"while true; do paplay '{wav}'; done"], env=self.env,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)

    def stop_desktop(self):
        if self.feeder:
            os.killpg(self.feeder.pid, signal.SIGKILL)
        for p in (self.pulse, self.notifier):
            if p:
                p.kill()
                p.wait()

    # --- the daemon -----------------------------------------------------------
    def start(self):
        with open(self.log_path, "a") as log:
            log.write(f"----- daemon start {time.strftime('%H:%M:%S')} -----\n")
        log = open(self.log_path, "a")
        self.proc = subprocess.Popen([self.bolo, "daemon", "--config", self.config_path],
                                     cwd=self.home, env=self.env, stdout=log, stderr=log)
        # Ready once the socket answers and the speech engine is up: the daemon
        # binds its socket before it writes and starts the sidecar on the data
        # disk, so a scenario that fills the disk right away must wait for both.
        end = time.time() + 30
        while time.time() < end and self.proc.poll() is None:
            if self.since_start("[fw] starting sidecar"):
                try:
                    c = socket.socket(socket.AF_UNIX)
                    c.connect(self.sock)
                    c.close()
                    return
                except OSError:
                    pass
            time.sleep(0.1)
        raise RuntimeError("daemon did not start:\n" + self.tail(20))

    def since_start(self, text):
        """Whether `text` is in the log since the daemon last started."""
        lines = self.lines()
        starts = [i for i, line in enumerate(lines) if line.startswith("----- daemon start")]
        return any(text in line for line in lines[starts[-1] if starts else 0:])

    def command(self, cmd):
        c = socket.socket(socket.AF_UNIX)
        c.settimeout(5)
        c.connect(self.sock)
        c.sendall((cmd + "\n").encode())
        reply = b""
        try:
            while not reply.endswith(b"\n"):
                chunk = c.recv(256)
                if not chunk:
                    break
                reply += chunk
        except OSError:
            pass
        c.close()
        return reply.decode().strip()

    def lines(self):
        with open(self.log_path, errors="replace") as f:
            return f.read().splitlines()

    def tail(self, n):
        return "\n".join(self.lines()[-n:])

    def wait_count(self, pattern, n, timeout):
        end = time.time() + timeout
        while time.time() < end:
            if sum(1 for line in self.lines() if re.search(pattern, line)) >= n:
                return True
            time.sleep(0.1)
        return False

    def wait_phase(self, phase, timeout):
        end = time.time() + timeout
        while time.time() < end:
            if self.command("status") == phase:
                return True
            time.sleep(0.2)
        return False

    def kill(self):
        self.proc.send_signal(signal.SIGKILL)
        self.proc.wait()

    def quit(self):
        if self.proc and self.proc.poll() is None:
            try:
                self.command("quit")
                self.proc.wait(timeout=5)
            except Exception:  # noqa: BLE001
                self.proc.kill()
                self.proc.wait()
        subprocess.run(["pkill", "-KILL", "-f", os.path.join(self.data, "fw-venv", "bin", "python")])

    # --- the user -------------------------------------------------------------
    def say(self, text):
        with open(os.path.join(self.home, "stt-next.txt"), "w") as f:
            f.write(text)

    def start_take(self):
        n = sum(1 for line in self.lines() if "toggle→capture_ms" in line)
        self.command("toggle")
        if not self.wait_count(r"toggle→capture_ms", n + 1, 10):
            raise RuntimeError("recording never started:\n" + self.tail(20))

    def dictate(self, text, seconds=3.0):
        self.say(text)
        self.start_take()
        time.sleep(seconds)
        self.command("toggle")
        return self.wait_phase("idle", 30)

    # --- the disk -------------------------------------------------------------
    def fill(self, leave=0):
        """Writes filler until the disk refuses, then frees `leave` bytes."""
        self.fillers += 1
        path = os.path.join(self.data, f"filler-{self.fillers}.bin")
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            while os.write(fd, b"\0" * 4096):
                pass
        except OSError:
            pass
        finally:
            os.close(fd)
        if leave:
            os.truncate(path, max(0, os.path.getsize(path) - leave))

    def free(self):
        for name in os.listdir(self.data):
            if name.startswith("filler-"):
                os.remove(os.path.join(self.data, name))

    def df(self):
        st = os.statvfs(self.data)
        return f"{st.f_bavail * st.f_frsize} bytes free of {st.f_blocks * st.f_frsize}"

    # --- what a user sees -----------------------------------------------------
    def history_lines(self):
        """(raw bytes, [(line number, row or None for a broken line)])"""
        path = os.path.join(self.data, "history.jsonl")
        raw = open(path, "rb").read() if os.path.exists(path) else b""
        rows = []
        for i, line in enumerate(raw.split(b"\n")):
            if line:
                try:
                    rows.append((i, json.loads(line)))
                except ValueError:
                    rows.append((i, None))
        return raw, rows

    def texts(self):
        return [row.get("text") for _, row in self.history_lines()[1] if row]

    def poll(self):
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/api/poll?history_rev=",
                                        timeout=5) as r:
                return json.loads(r.read())
        except Exception as e:  # noqa: BLE001
            return {"error": str(e)}

    def recordings(self):
        """[(name, size, data bytes the header declares or None)]"""
        path = os.path.join(self.data, "recordings")
        out = []
        for name in sorted(os.listdir(path)) if os.path.isdir(path) else []:
            full = os.path.join(path, name)
            size = os.path.getsize(full)
            declared = None
            if size >= 44:
                with open(full, "rb") as f:
                    declared = struct.unpack("<I", f.read(44)[40:44])[0]
            out.append((name, size, declared))
        return out

    def checkpoints(self):
        path = os.path.join(self.data, "recovery")
        names = sorted(os.listdir(path)) if os.path.isdir(path) else []
        return [(n, os.path.getsize(os.path.join(path, n))) for n in names if n.endswith(".pcm")]

    def pasted(self):
        p = os.path.join(self.home, "pasted.txt")
        return open(p).read().splitlines() if os.path.exists(p) else []

    def notifications(self):
        p = os.path.join(self.home, "notifications.jsonl")
        return [json.loads(line)["body"] for line in open(p) if line.strip()] if os.path.exists(p) else []

    def show(self, title):
        """Prints what is on disk and on screen now."""
        raw, rows = self.history_lines()
        print(f"\n--- {title} ---")
        print(f"disk: {self.df()}")
        newline = raw.endswith(b"\n") if raw else "-"
        print(f"history.jsonl: {len(raw)} bytes, ends with a newline: {newline}")
        for i, row in rows:
            if row is None:
                line = raw.split(b"\n")[i]
                print(f"  line {i}: BROKEN ({len(line)} bytes) ...{line[-60:]!r}")
            elif not str(row.get("text", "")).startswith("Made-up"):
                print(f"  line {i}: {row.get('text')!r}")
        for name, size, declared in self.recordings():
            state = "whole" if declared == size - 44 and size > 44 else f"CUT OFF (header says {declared})"
            print(f"  recordings/{name}: {size} bytes, {state}")
        for name, size in self.checkpoints():
            print(f"  recovery/{name}: {size} bytes ({size / 32000:.2f}s of speech)")
        print(f"  dashboard notices: {self.poll().get('save_notices', '(daemon not running)')}")


class Checks:
    def __init__(self, name):
        self.name = name
        self.problems = []

    def expect(self, ok, problem):
        if not ok and problem not in self.problems:
            self.problems.append(problem)
        return ok

    def intact(self, rig, final=False):
        """What must hold at every point: no broken history line, no recording
        cut off under its final name, and (at the end) no temp files left."""
        raw, rows = rig.history_lines()
        broken = [i for i, row in rows if row is None]
        self.expect(not broken, f"history lines {broken} are broken")
        self.expect(not raw or raw.endswith(b"\n"), "history ends in a half line")
        for name, size, declared in rig.recordings():
            self.expect(declared == size - 44 and size > 44 and not name.startswith("."),
                        f"recordings/{name} is cut off or empty ({size} bytes)")
        if final:
            tmp = os.path.join(rig.data, "tmp")
            left = os.listdir(tmp) if os.path.isdir(tmp) else []
            self.expect(not left, f"temp files left behind: {left}")

    def once_in_order(self, rig, said):
        texts = rig.texts()
        for text in said:
            self.expect(texts.count(text) == 1, f"{text!r} is in the history {texts.count(text)} times")
        order = [t for t in texts if t in said]
        self.expect(order == [t for t in said if t in order], f"history out of order: {order}")

    def told(self, rig):
        notes = rig.notifications()
        self.expect(any(n.startswith("Your disk is full") for n in notes),
                    "the user was never told the disk was full")
        self.expect(any(n.startswith(("Your disk is almost full", "Your disk is full.")) for n in notes),
                    "the user was never warned as a take started")

    def report(self):
        print(f"\n{self.name}: {'PASS' if not self.problems else 'FAIL'}")
        for p in self.problems:
            print(f"  - {p}")
        return not self.problems


def seed_history(rig, short_of_page):
    """Made-up earlier rows ending `short_of_page` bytes before a 4 KiB page,
    so the next rows need new space on the disk."""
    rows = [{"id": f"rec_seed{i}", "ts": 1700000000 + i, "kind": "dictation",
             "text": f"Made-up earlier dictation {i}.", "audio_id": None, "duration_s": 1.0,
             "images": None} for i in range(8)]
    body = "".join(json.dumps(r, separators=(",", ":")) + "\n" for r in rows)
    rows[-1]["text"] += " " + "x" * (4096 - short_of_page - len(body.encode()) - 1)
    body = "".join(json.dumps(r, separators=(",", ":")) + "\n" for r in rows)
    assert len(body.encode()) == 4096 - short_of_page
    path = os.path.join(rig.data, "history.jsonl")
    with open(path, "w") as f:
        f.write(body)
    os.chmod(path, 0o600)


def keep_tmp_off_disk(rig):
    """Puts Bolo's private temp dir (the speech engine's copy of the audio) on a
    roomy owner-only dir, so only the history, recording and checkpoint writes
    meet the full disk."""
    roomy = os.path.join(rig.home, "roomy-tmp")
    os.makedirs(roomy, mode=0o700)
    os.symlink(roomy, os.path.join(rig.data, "tmp"))


def scenario_default(rig):
    """The default setup: dictate on a full disk, free space, dictate again."""
    c = Checks("default: dictating on a full disk")
    rig.start()
    rig.dictate("Spoken before the disk filled.")
    rig.fill()
    print(f"\nfilled the disk: {rig.df()}")
    rig.dictate("Spoken on a full disk.")
    rig.show("after dictating on the full disk")
    c.intact(rig)
    c.expect("Spoken on a full disk." in rig.pasted(), "the words spoken on the full disk were not pasted")
    rig.free()
    rig.dictate("Spoken once space was back.")
    rig.show("after freeing space and dictating again")
    said = ["Spoken before the disk filled.", "Spoken on a full disk.", "Spoken once space was back."]
    c.once_in_order(rig, said)
    rig.quit()
    rig.say("Recovered speech from a checkpoint.")
    rig.start()
    rig.wait_count(r"\[recovery\] dictations=", 1, 10)
    time.sleep(1)
    rig.show("after restarting Bolo (recovery pass)")
    c.intact(rig, final=True)
    c.once_in_order(rig, said)
    c.expect("Recovered speech from a checkpoint." not in rig.texts(),
             "recovery added a second row for a saved dictation")
    c.told(rig)
    return c.report()


def scenario_history(rig):
    """(a) The history row meets the full disk part way through a page."""
    c = Checks("history: a row cut short by a full disk")
    keep_tmp_off_disk(rig)
    seed_history(rig, 120)
    rig.start()
    rig.fill()
    print(f"\nfilled the disk: {rig.df()}")
    rig.dictate("Spoken on a full disk.")
    rig.show("after dictating on the full disk")
    c.intact(rig)
    c.expect("Spoken on a full disk." in rig.pasted(), "the words were not pasted")
    rig.free()
    rig.dictate("Spoken once space was back.")
    rig.show("after freeing space and dictating again")
    c.intact(rig, final=True)
    c.once_in_order(rig, ["Spoken on a full disk.", "Spoken once space was back."])
    dashboard = [str(r.get("text")) for r in rig.poll().get("history", [])]
    c.expect("Spoken once space was back." in dashboard, "the dashboard does not show the next dictation")
    c.told(rig)
    return c.report()


def scenario_checkpoint(rig):
    """(c) The disk is full as a take starts, space comes back, Bolo is killed."""
    c = Checks("checkpoint: space comes back mid-take, then a crash")
    keep_tmp_off_disk(rig)
    rig.start()
    rig.fill()
    rig.say("Words of a take cut short by a crash.")
    t0 = time.time()
    rig.start_take()
    failed = rig.wait_count(r"checkpoint failed", 1, 15)
    c.expect(failed, "no checkpoint write met the full disk")
    time.sleep(0.5)
    rig.free()
    print(f"freed space {time.time() - t0:.1f}s into the take")
    time.sleep(4.0)
    rig.kill()
    rig.show("right after the kill, 4s after space came back")
    seconds = sum(size for _, size in rig.checkpoints()) / 32000
    c.expect(seconds >= 3.0, f"the checkpoint kept {seconds:.2f}s of speech after space came back")
    rig.start()
    rig.wait_count(r"\[recovery\] (recovered|dictations=)", 1, 20)
    time.sleep(1)
    rig.show("after restarting Bolo (recovery pass)")
    c.intact(rig, final=True)
    c.expect("Words of a take cut short by a crash." in rig.texts(), "the take was not recovered")
    longest = max([(size - 44) / 32000 for _, size, _ in rig.recordings()] or [0])
    c.expect(longest >= 3.0, f"the recovered recording has {longest:.2f}s of speech")
    return c.report()


def scenario_loop(rig, takes=10, leave=0):
    """The verification loop: dictate on and on as the disk fills, free space,
    dictate again, restart."""
    c = Checks(f"loop: {takes} dictations into a full disk")
    seed_history(rig, 400)
    rig.start()
    said = []
    for i in range(1, takes + 1):
        text = f"Loop dictation number {i}."
        rig.dictate(text, seconds=2.5)
        said.append(text)
        c.intact(rig)
        c.expect(text in rig.pasted(), f"{text!r} was not pasted")
        if i == 1:
            rig.fill(leave=leave)
            print(f"\nfilled the disk: {rig.df()}")
    rig.show(f"after {takes} dictations")
    rig.free()
    rig.dictate("Loop dictation once space was back.")
    said.append("Loop dictation once space was back.")
    rig.show("after freeing space and dictating again")
    notices = rig.poll().get("save_notices", [])
    c.expect(not [n for n in notices if "when you last dictated" in n],
             f"the dashboard still says the last dictation was not saved: {notices}")
    rig.quit()
    rig.say("Recovered speech from a checkpoint.")
    rig.start()
    rig.wait_count(r"\[recovery\] dictations=", 1, 15)
    time.sleep(1)
    rig.show("after restarting Bolo (recovery pass)")
    c.intact(rig, final=True)
    c.once_in_order(rig, said)
    c.expect("Recovered speech from a checkpoint." not in rig.texts(),
             "recovery added a second row for a saved dictation")
    c.told(rig)
    return c.report()


def scenario_notice(rig, hold):
    """Keeps a dashboard up with the save notice showing, for a look."""
    seed_history(rig, 120)
    rig.start()
    rig.fill()
    rig.dictate("Spoken on a full disk.")
    trigger = os.path.join(rig.home, "free-now")
    print(f"\nDASHBOARD http://127.0.0.1:{rig.port}/ for {hold:.0f}s; touch {trigger} to free space",
          flush=True)
    end = time.time() + hold
    while time.time() < end:
        if os.path.exists(trigger):
            os.remove(trigger)
            rig.free()
            rig.dictate("Spoken once space was back.")
            print("freed space and dictated again", flush=True)
        time.sleep(0.5)
    return True


SCENARIOS = ["default", "history", "checkpoint", "loop"]


def inside(args):
    rig = Rig(args.bolo, args.home)
    print(f"tiny disk at {rig.data}: {rig.df()}")
    rig.start_desktop()
    try:
        name = args.scenarios[0]
        if name == "notice":
            return scenario_notice(rig, args.hold)
        if name == "loop":
            return scenario_loop(rig, args.takes)
        return {"default": scenario_default, "history": scenario_history,
                "checkpoint": scenario_checkpoint}[name](rig)
    finally:
        rig.quit()
        if args.log:
            print("\n--- daemon log ---\n" + "\n".join(rig.lines()))
        rig.stop_desktop()


def run_one(args, name):
    """Runs one scenario in its own namespace, on its own tiny disk."""
    home = tempfile.mkdtemp(prefix=f"bolo-diskfull-{name}-", dir=args.scratch)
    data = os.path.join(home, ".local", "share", "bolo")
    os.makedirs(data)
    inner = [sys.executable, os.path.abspath(__file__), "--inside", "--home", home,
             "--bolo", os.path.abspath(args.bolo), "--hold", str(args.hold),
             "--takes", str(args.takes)] + (["--log"] if args.log else []) + [name]
    script = (f"mount -t tmpfs -o size={args.size},mode=0700 tmpfs '{data}' && "
              "exec unshare --user --map-user=$OUTER_UID --map-group=$OUTER_GID "
              "dbus-run-session -- \"$@\"")
    env = dict(os.environ, OUTER_UID=str(os.getuid()), OUTER_GID=str(os.getgid()))
    try:
        return subprocess.call(["unshare", "-rm", "sh", "-c", script, "sh"] + inner, env=env) == 0
    finally:
        shutil.rmtree(home, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--bolo", required=True, help="the bolo binary to test")
    ap.add_argument("--size", default="1m", help="size of the tiny disk (default 1m)")
    ap.add_argument("--takes", type=int, default=10, help="dictations in the loop")
    ap.add_argument("--hold", type=float, default=300, help="seconds `notice` keeps the dashboard up")
    ap.add_argument("--scratch", default="/tmp", help="where scratch HOMEs go (short: the socket path is limited)")
    ap.add_argument("--log", action="store_true", help="print the daemon log after each scenario")
    ap.add_argument("--inside", action="store_true", help=argparse.SUPPRESS)
    ap.add_argument("--home", help=argparse.SUPPRESS)
    ap.add_argument("scenarios", nargs="*", metavar="SCENARIO",
                    help=f"any of {', '.join(SCENARIOS + ['notice'])} (default: all but notice)")
    args = ap.parse_args()
    unknown = [s for s in args.scenarios if s not in SCENARIOS + ["notice"]]
    if unknown:
        ap.error(f"unknown scenario: {', '.join(unknown)}")
    if args.inside:
        sys.exit(0 if inside(args) else 1)
    results = {name: run_one(args, name) for name in args.scenarios or SCENARIOS}
    print("\nSUMMARY: " + ", ".join(f"{k}={'PASS' if v else 'FAIL'}" for k, v in results.items()))
    sys.exit(0 if all(results.values()) else 1)


if __name__ == "__main__":
    main()
