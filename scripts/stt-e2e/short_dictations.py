#!/usr/bin/env python3
"""Makes short dictations with macOS voices, for the ignored test
`short_dictations_keep_their_words` in src/stt/whisper.rs.

    python3 scripts/stt-e2e/short_dictations.py /tmp/short
    HOME=<scratch home with the model> BOLO_SHORT_DICTATIONS=/tmp/short \\
        cargo test short_dictations_keep_their_words -- --ignored --nocapture

Each is what people do: an opening word, a pause, then the sentence, heard by a
laptop's microphone across a room with some echo. `NNN.wav` is the sound and
`NNN.txt` what was said. The last ones are only noise and say nothing. The same
clips come out every time. Nothing is played.
"""
import array
import math
import os
import random
import subprocess
import sys
import wave

RATE = 16000
VOICES = ["Daniel", "Aman", "Samantha", "Rishi", "Karen", "Moira"]
OPENINGS = ["Um", "So", "Uh, okay", "Hmm", "And", "Right, so", "Yeah", "Acha", "Haan, so"]
SENTENCES = [
    "Remind me to call the bank.",
    "Open the second file and rename the function so that it says what it does.",
    "The tests pass on my machine, but they fail on the server.",
    "No, keep the old colour, but make the border thinner.",
    "Let us move the meeting to Friday. Thursday is full, and I would like everybody to read the plan first.",
    "The customer wants a smaller box. The one we sent was too big for the shelf, and it cost more to post.",
    "I read the whole report last night. The numbers for the north look right to me, but the numbers for the south do not.",
    "Can you check why the build is slow? I think it started on Monday. Do not change anything yet, just tell me what you find.",
]


def say(voice, text, rate, path):
    subprocess.run(["say", "-v", voice, "-r", str(rate), "-o", path, "--file-format=WAVE",
                    f"--data-format=LEI16@{RATE}", text], check=True)
    with wave.open(path) as w:
        return list(array.array("h", w.readframes(w.getnframes())))


def muffle(samples, cutoff):
    k, y, out = 1 - math.exp(-2 * math.pi * cutoff / RATE), 0.0, []
    for x in samples:
        y += k * (x - y)
        out.append(y)
    return out


def echo(samples):
    out = [float(x) for x in samples] + [0.0] * 6400
    for delay, gain in ((720, 0.6), (1330, 0.5), (2210, 0.4), (3490, 0.3), (5200, 0.2)):
        for i, x in enumerate(samples):
            out[i + delay] += gain * x
    return out


def write(folder, n, samples, said):
    with wave.open(os.path.join(folder, f"{n:03}.wav"), "w") as w:
        w.setparams((1, 2, RATE, 0, "NONE", ""))
        w.writeframes(array.array("h", [max(-32768, min(32767, round(x))) for x in samples]).tobytes())
    with open(os.path.join(folder, f"{n:03}.txt"), "w") as f:
        f.write(said)


def main():
    folder = sys.argv[1]
    os.makedirs(folder, exist_ok=True)
    rng, scratch, n = random.Random(1), os.path.join(folder, "voice.wav"), 0
    for sentence in SENTENCES * 3:
        for voice in VOICES:
            opening, rate = rng.choice(OPENINGS), rng.choice([175, 215])
            cutoff = rng.choice([1400, 1800, 2500, 4000])
            pause = [0] * rng.randint(3 * RATE // 4, 2 * RATE)
            sound = say(voice, opening, rate, scratch) + pause + say(voice, sentence, rate, scratch)
            sound = muffle(muffle(echo(sound), cutoff), cutoff)
            loudness, target = math.sqrt(sum(x * x for x in sound) / len(sound)), rng.choice([40, 70, 120, 250])
            sound = [0] * 4800 + [x * target / loudness for x in sound] + [0] * 9600
            noise = target * rng.choice([0.03, 0.08, 0.15])
            write(folder, n, [x + rng.gauss(0, noise) for x in sound], f"{opening}. {sentence}")
            n += 1
    os.remove(scratch)
    for seconds in (3, 8, 20):
        for level in (0, 5, 60, 400):
            write(folder, n, [rng.gauss(0, level) for _ in range(seconds * RATE)], "")
            n += 1
    print(f"{n} dictations in {folder}")


if __name__ == "__main__":
    main()
