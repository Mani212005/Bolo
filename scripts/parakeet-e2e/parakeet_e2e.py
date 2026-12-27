#!/usr/bin/env python3
"""Checks the Parakeet engine with its real model, on a Mac with Apple silicon.

    scripts/build-parakeet.sh target/debug
    cargo build && target/debug/bolo model download parakeet   # 483 MB
    python3 scripts/parakeet-e2e/parakeet_e2e.py helper
    python3 scripts/parakeet-e2e/parakeet_e2e.py dictate

`helper` talks to bolo-parakeet alone. Bolo cuts a recording at pauses and transcribes the pieces
while it is spoken: there must be no more wrong words than from the whole recordings in one go,
with pauses inside sentences and a loud fan too, and 10 minutes must fit in 200 MB.
`dictate` runs a scratch daemon with a made-up microphone (see scripts/focus-e2e) and dictates.

All speech is made here with macOS's `say`. Times are printed, not checked: GitHub's Macs are
virtual machines without a Neural Engine, much slower than a real one.
"""

import argparse
import difflib
import json
import os
import random
import re
import signal
import struct
import subprocess
import sys
import tempfile
import time
import wave

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
MODELS = os.path.expanduser("~/.local/share/bolo/models")
SHORT = "Please move the garden meeting to Thursday morning, and tell the others about it."
RATE = 16000


def made_up(words, pause=""):
    """Plain sentences that nobody has said, always the same ones. `pause` stands inside each."""
    rng = random.Random(7)
    people = ["The baker", "My neighbour", "The new teacher", "Our captain", "A young painter", "The old farmer"]
    actions = ["carried", "painted", "forgot", "repaired", "borrowed", "described", "measured", "sold"]
    things = ["the wooden table", "a heavy basket", "the broken window", "seven green bottles", "the long letter",
              "a small bicycle", "the kitchen clock", "an empty suitcase"]
    ends = ["before the rain started", "near the railway station", "because the shop was closed",
            "while the children were asleep", "after a quiet breakfast", "on the way to the harbour",
            "and nobody noticed until Friday", "without asking for any help"]
    text = []
    while sum(len(s.split()) for s in text) < words:
        text.append(" ".join([rng.choice(people), rng.choice(actions), rng.choice(things) + pause, rng.choice(ends)]) + ".")
    return " ".join(text)


def say(text, path, rate=RATE, kind="LEI16"):
    subprocess.run(["say", "-v", "Samantha", "-o", path, "--file-format=WAVE", f"--data-format={kind}@{rate}"],
                   input=text, text=True, check=True)


def samples(path):
    with wave.open(path) as w:
        assert (w.getframerate(), w.getnchannels(), w.getsampwidth()) == (RATE, 1, 2)
        return w.readframes(w.getnframes())


def words(text):
    return re.findall(r"[a-z]+", text.lower())


def mistakes(said, heard):
    changes = difflib.SequenceMatcher(None, words(said), words(heard), autojunk=False).get_opcodes()
    return sum(max(b - a, d - c) for kind, a, b, c, d in changes if kind != "equal")


def with_noise(sound):
    """A loud fan: no pause is silent any more."""
    rng = random.Random(7)
    values = struct.unpack(f"<{len(sound) // 2}h", sound)
    return struct.pack(f"<{len(values)}h", *(max(-32768, min(32767, int(v + rng.gauss(0, 400)))) for v in values))


def likeness(a, b):
    return difflib.SequenceMatcher(None, words(a), words(b), autojunk=False).ratio()


class Checks:
    def __init__(self):
        self.failed = []

    def __call__(self, what, ok):
        print(f"  {'ok  ' if ok else 'FAIL'}  {what}", flush=True)
        if not ok:
            self.failed.append(what)


class Helper:
    def __init__(self, binary, whole=False):
        model = os.path.join(MODELS, "parakeet-tdt-0.6b-v3")
        started = time.monotonic()
        self.proc = subprocess.Popen([binary, model], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     env=dict(os.environ, **({"BOLO_PARAKEET_WHOLE": "1"} if whole else {})))
        assert "ready" in self.read()
        print(f"  ready after {time.monotonic() - started:.1f} s", flush=True)

    def read(self):
        return json.loads(self.proc.stdout.readline())

    def send(self, op, id, sound=b""):
        self.proc.stdin.write(json.dumps({"op": op, "id": id, "bytes": len(sound)}).encode() + b"\n" + sound)
        self.proc.stdin.flush()

    def speak(self, id, sound, speed):
        """As a microphone would, `speed` times as fast; keeps the last second for the stop."""
        chunk, started = 1024, time.monotonic()
        end = max(0, len(sound) - 2 * RATE)
        end -= end % chunk
        for at in range(0, end, chunk):
            self.send("audio", id, sound[at:at + chunk])
            time.sleep(max(0, started + (at + chunk) / 2 / RATE / speed - time.monotonic()))
        return sound[end:]

    def heard(self):
        answer = self.read()
        assert "heard" in answer, answer
        return answer["heard"]

    def close(self):
        self.proc.stdin.close()
        return self.proc.wait(timeout=20)


def check_helper(args, check, work):
    clips = {}
    texts = {
        "short": SHORT,
        "20 s": made_up(50),
        "2 min": made_up(330),
        "2 min, pauses inside sentences": made_up(330, " [[slnc 800]]"),
        "2 min, loud fan": made_up(330),
        "10 min": made_up(1700),
    }
    for name, text in texts.items():
        path = os.path.join(work, "clip.wav")
        say(text, path)
        sound = samples(path)
        clips[name] = (text.replace(" [[slnc 800]]", ""), with_noise(sound) if "fan" in name else sound)
    wrong = [0, 0]
    whole = Helper(args.helper, whole=True)
    for number, (name, (text, sound)) in enumerate(clips.items(), 1):
        seconds = len(sound) / 2 / RATE
        whole.send("finish", number, sound)
        reference = whole.heard()
        spoken = Helper(args.helper)
        rest = spoken.speak(number, sound, speed=max(1, seconds / 60))
        spoken.send("finish", number, rest)
        answer = spoken.heard()
        said = len(words(text))
        errors = mistakes(text, reference["text"]), mistakes(text, answer["text"])
        print(f"  {name}: {seconds:.0f} s; whole {reference['ms']} ms, at the stop {answer['ms']} ms; "
              f"of {said} words wrong: whole {errors[0]}, pieces {errors[1]}, "
              f"differ {mistakes(reference['text'], answer['text'])}; full stops: said {text.count('.')}, "
              f"whole {reference['text'].count('.')}, pieces {answer['text'].count('.')}; "
              f"peak {answer['peak_mb']} MB", flush=True)
        wrong = [a + b for a, b in zip(wrong, errors)]
        # A cut may cost a word in one clip and save one in another: the sum below is strict.
        check(f"{name}: hardly more wrong words than from the whole recording", errors[1] <= errors[0] + said * 0.01)
        check(f"{name}: under 200 MB", answer["peak_mb"] < 200)
        starts = [token[1] for token in answer["tokens"]]
        check(f"{name}: every word has its time",
              "".join(token[0] for token in answer["tokens"]).split() == answer["text"].split()
              and starts == sorted(starts) and 0 <= starts[0] and starts[-1] <= seconds)
        check(f"{name}: ends with Bolo", spoken.close() == 0)

    print(f"  all: words wrong: whole {wrong[0]}, pieces {wrong[1]}", flush=True)
    check("all: no more wrong words than from the whole recordings", wrong[1] <= wrong[0])

    # The same pieces, however the sound arrives. The second time the stop comes while the helper
    # is busy with what it has.
    spoken = Helper(args.helper)
    sound = clips["2 min"][1]
    spoken.send("finish", 1, sound)
    at_once = spoken.heard()["text"]
    early = 80 * 2 * RATE
    spoken.send("audio", 2, sound[:early])
    time.sleep(0.2)
    spoken.send("finish", 2, sound[early:])
    in_two = spoken.heard()["text"]
    rest = spoken.speak(3, sound, speed=20)
    spoken.send("finish", 3, rest)
    as_speech = spoken.heard()["text"]
    print(f"  2 min again: words that differ from a file: stop while busy {mistakes(at_once, in_two)}, "
          f"speech {mistakes(at_once, as_speech)}", flush=True)
    check("2 min: the stop while the helper is busy loses nothing", in_two == at_once)
    check("2 min: a file gives the same text as speech", as_speech == at_once)
    spoken.close()

    # Two at once, a cancelled one and one that is too short.
    (_, first), (_, second) = clips["short"], clips["20 s"]
    ids = 11, 12, 13, 14
    whole.speak(ids[0], first, speed=50)
    whole.send("cancel", ids[0])
    rest = whole.speak(ids[1], second, speed=50)
    more = whole.speak(ids[2], first, speed=50)
    whole.send("finish", ids[1], rest)
    whole.send("finish", ids[2], more)
    whole.send("finish", ids[3], first[:1000])
    texts = {answer["id"]: answer["text"] for answer in (whole.heard(), whole.heard())}
    check("two at once keep their own words, and the cancelled one is gone",
          texts.keys() == {12, 13} and likeness(texts[12], clips["20 s"][0]) > 0.9
          and likeness(texts[13], SHORT) > 0.9)
    check("a recording that is too short is refused", whole.read()["failed"]["id"] == 14)
    whole.close()


def check_dictations(args, check, work):
    sys.path.insert(0, os.path.join(REPO, "scripts", "focus-e2e"))
    from focus_e2e import Daemon

    speech = os.path.join(work, "speech.wav")
    say(SHORT, speech, rate=48000, kind="LEF32")
    with open(speech, "rb") as f:
        data = f.read()
    at = data.index(b"data")
    raw = os.path.join(work, "speech.f32")
    with open(raw, "wb") as f:
        f.write(data[at + 8:at + 8 + struct.unpack("<I", data[at + 4:at + 8])[0]])
    length = os.path.getsize(raw) / 4 / 48000

    class Scratch(Daemon):
        engine = "parakeet"

        def prepare(self, bin_dir, venv, env):
            os.symlink(os.path.abspath(args.helper), os.path.join(self.home, "real-helper"))
            # Bolo looks for the helper beside itself. This one leaves its process id.
            path = os.path.join(bin_dir, "bolo-parakeet")
            with open(path, "w") as f:
                f.write('#!/bin/sh\necho $$ > "$HOME/helper.pid"\nexec "$HOME/real-helper" "$@"\n')
            os.chmod(path, 0o755)
            os.symlink(MODELS, os.path.join(self.home, ".local", "share", "bolo", "models"))
            env.update(BOLO_TEST_SPEECH=raw, BOLO_PARAKEET_PATIENCE="20")
            return [(r'^provider = "[\w-]+"', f'provider = "{self.engine}"'),
                    (r'(?s)(\[stt.whisper\]\n.*?)^model = "[^"]+"', r'\1model = "tiny.en"')]

        def helper_ready(self, times):
            self.wait(lambda: self.log().count("[parakeet] ready after") >= times, 300, "the helper")

        def signal_helper(self, which):
            with open(os.path.join(self.home, "helper.pid")) as f:
                os.kill(int(f.read()), which)

        def rows(self):
            path = os.path.join(self.home, ".local", "share", "bolo", "history.jsonl")
            if not os.path.exists(path):
                return []
            with open(path) as f:
                return [json.loads(line)["text"] for line in f]

        def speak(self, during=lambda: None):
            """One dictation: its text, and what the daemon logged meanwhile."""
            before, logged = len(self.rows()), len(self.log())
            self.events.clear()
            captures = self.log().count("capture_ms=")
            self.command("toggle")
            self.wait(lambda: self.log().count("capture_ms=") > captures, 10, "the recording to start")
            time.sleep(length / 2)
            during()
            time.sleep(length / 2 + 0.3)
            self.stop()
            self.wait(lambda: len(self.rows()) > before, 120, "the text")
            self.wait(lambda: self.saw(phase="idle"), 10, "the end")
            print(f"  wrote: {self.rows()[-1]}", flush=True)
            return self.rows()[-1], self.log()[logged:]

    class Whisper(Scratch):
        engine = "whisper"

    daemon = Whisper(args.bolo, stub_paste=True)
    try:
        text, log = daemon.speak()
        check("with Whisper chosen, Whisper has the words", "[whisper] model" in log and likeness(text, SHORT) > 0.8)
        check("with Whisper chosen, nothing of Parakeet runs",
              "parakeet" not in daemon.log() and not os.path.exists(os.path.join(daemon.home, "helper.pid")))
    finally:
        daemon.close()

    daemon = Scratch(args.bolo, stub_paste=True)
    try:
        text, log = daemon.speak()
        check("a dictation before the helper is ready has its words", likeness(text, SHORT) > 0.8)
        daemon.helper_ready(1)
        for turn in ("first", "second"):
            text, log = daemon.speak()
            print("  " + (re.search(r"\[parakeet\] latency.*", log) or [""])[0], flush=True)
            check(f"{turn} dictation: Parakeet heard it", "[parakeet] latency" in log and "[whisper]" not in log)
            check(f"{turn} dictation: what was said", likeness(text, SHORT) > 0.9)

        def pause():
            daemon.command("pause")
            daemon.wait(lambda: daemon.saw(phase="paused"), 5, "the pause")
            daemon.command("pause")

        text, log = daemon.speak(pause)
        check("a paused dictation is heard in two parts", log.count("[parakeet] latency") == 2)
        check("a paused dictation keeps its beginning", "garden" in text.lower())

        subprocess.run(["pbcopy"], input="https://bolo.example/plan", text=True, check=True)
        text, log = daemon.speak(lambda: daemon.command("quick-splice"))
        check("a paste into the dictation stands between two parts",
              log.count("[parakeet] latency") == 2 and "https://bolo.example/plan" in text)

        text, log = daemon.speak(lambda: daemon.signal_helper(signal.SIGKILL))
        check("the helper dies: Whisper has the words", "[whisper] model" in log and likeness(text, SHORT) > 0.8)
        daemon.helper_ready(2)
        text, log = daemon.speak(lambda: daemon.signal_helper(signal.SIGSTOP))
        check("the helper hangs: Whisper has the words", "[whisper] model" in log and likeness(text, SHORT) > 0.8)
        daemon.helper_ready(3)
        text, log = daemon.speak()
        check("a new helper does the work again", "[parakeet] latency" in log and likeness(text, SHORT) > 0.9)
        said = [word for word in words(SHORT) if len(word) > 5]
        # whisper.cpp prints its tokens too, but only in debug builds of Bolo, as this one.
        leaks = [line for line in daemon.log().splitlines()
                 if any(word in line.lower() for word in said) and not line.startswith("whisper_full_with_state: ")]
        print("".join(f"  log: {line}\n" for line in leaks), end="", flush=True)
        check("the log has none of the words", not leaks)
        with open(os.path.join(daemon.home, "helper.pid")) as f:
            helper = int(f.read())
        daemon.command("quit")
        daemon.wait(lambda: not alive(helper), 5, "the helper to end")
        check("the helper ends with Bolo", True)
    finally:
        daemon.close()


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("part", choices=["helper", "dictate"])
    ap.add_argument("--bolo", default=os.path.join(REPO, "target/debug/bolo"))
    ap.add_argument("--helper", default=os.path.join(REPO, "target/debug/bolo-parakeet"))
    args = ap.parse_args()
    check = Checks()
    with tempfile.TemporaryDirectory(prefix="bolo-parakeet-e2e-") as work:
        {"helper": check_helper, "dictate": check_dictations}[args.part](args, check, work)
    if check.failed:
        sys.exit(f"{len(check.failed)} failed")


if __name__ == "__main__":
    main()
