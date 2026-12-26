#!/usr/bin/env python3
"""Installs faster-whisper as Bolo does for a new user, and has Bolo's engine
script read an mp3 and an m4a, as when they are dropped on the settings page.

    python3 scripts/stt-e2e/dropped_files.py

The newest versions of everything are taken on purpose: a new user gets them too.
Needs the network, for the packages and for the smallest model (75 MB).
"""
import base64
import json
import os
import subprocess
import sys
import tempfile
import venv

HERE = os.path.dirname(os.path.abspath(__file__))
SERVER = os.path.join(HERE, "..", "..", "src", "stt", "fw_server.py")


def main():
    failures = 0
    with tempfile.TemporaryDirectory(prefix="bolo-fw-") as fresh:
        venv.create(fresh, with_pip=True)
        python = os.path.join(fresh, "bin", "python")
        # The same command as ensure_venv in src/stt/fasterwhisper.rs.
        subprocess.run([os.path.join(fresh, "bin", "pip"), "install", "--quiet", "faster-whisper"], check=True)
        subprocess.run([python, "-m", "pip", "list"], check=True)
        requests = ""
        names = ["dropped.mp3", "dropped.m4a"]
        for name in names:
            with open(os.path.join(HERE, name), "rb") as f:
                requests += json.dumps({"wav": base64.b64encode(f.read()).decode(), "initial_prompt": None}) + "\n"
        done = subprocess.run([python, SERVER, "tiny.en", "4"], input=requests, stdout=subprocess.PIPE,
                              text=True, timeout=600)
        replies = [json.loads(line) for line in done.stdout.splitlines()]
        if len(replies) != len(names):
            sys.exit(f"{len(replies)} replies to {len(names)} files")
        for name, reply in zip(names, replies):
            ok = "login task to friday" in reply.get("text", "").lower()
            failures += not ok
            print(f"  {'ok  ' if ok else 'FAIL'}  {name}: {reply}", flush=True)
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
