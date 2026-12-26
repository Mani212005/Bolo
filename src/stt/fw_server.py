"""Bolo faster-whisper sidecar: JSON lines over stdin/stdout.

Request:  {"wav": "<a 16k mono WAV file in base64>", "initial_prompt": "..." | null}
Reply:    {"text": "...", "latency_ms": 123}  or  {"error": "..."}
The model loads once at startup; "ready" is printed on stderr when done.
"downloading" is printed on stderr first when the model is not cached yet.
"""
import base64
import io
import json
import os
import sys
import time
import wave

import numpy as np
from faster_whisper import WhisperModel
from faster_whisper.utils import download_model


def is_cached(name):
    if os.path.isdir(name):
        return True
    try:
        path = download_model(name, local_files_only=True)
    except Exception:  # noqa: BLE001 - any miss means a download
        return False
    return os.path.isfile(os.path.join(path, "model.bin"))


def samples(wav):
    """What faster-whisper makes of a file with these bytes. Its own reader needs PyAV,
    and fails with some versions of it."""
    with wave.open(io.BytesIO(base64.b64decode(wav))) as w:
        pcm = w.readframes(w.getnframes())
    return np.frombuffer(pcm, np.int16).astype(np.float32) / 32768.0


model_name = sys.argv[1]
raw_threads = int(sys.argv[2])
# macOS Apple Silicon performs best with 4 compute threads to avoid thread contention across E/P cores
threads = min(4, max(1, raw_threads))
if not is_cached(model_name):
    print("downloading", file=sys.stderr, flush=True)
model = WhisperModel(model_name, device="cpu", compute_type="int8", cpu_threads=threads)
print("ready", file=sys.stderr, flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
        t0 = time.monotonic()
        segments, _info = model.transcribe(
            samples(req["wav"]),
            language="en",
            beam_size=1,
            initial_prompt=req.get("initial_prompt"),
            vad_filter=False,
        )
        text = "".join(s.text for s in segments).strip()
        reply = {"text": text, "latency_ms": int((time.monotonic() - t0) * 1000)}
    except Exception as e:  # noqa: BLE001 - report everything to the daemon
        reply = {"error": str(e)}
    print(json.dumps(reply), flush=True)
