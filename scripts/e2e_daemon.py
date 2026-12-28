"""Helpers for the private daemons run by the end-to-end checks."""

import os
import re
import shutil
import socket
import subprocess
import time


def offline_env(env):
    """Keep a placeholder key and route network requests to a closed local port."""
    for key in ("GROQ_API_KEY", "TYPESAFE_API_KEY", "OPENROUTER_API_KEY", "NO_PROXY", "no_proxy"):
        env.pop(key, None)
    env["GROQ_API_KEY"] = "e2e-" + "placeholder"
    for var in ("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "https_proxy", "http_proxy", "all_proxy"):
        env[var] = "http://127.0.0.1:9"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class CommandSocket:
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


class LoggedDaemon(CommandSocket):
    def wait_ready(self):
        end = time.time() + self.ready_timeout
        while time.time() < end:
            try:
                c = socket.socket(socket.AF_UNIX)
                c.connect(self.sock)
                c.close()
                return True
            except OSError:
                time.sleep(0.1)
        return False

    def lines(self):
        with open(self.log_path) as f:
            return f.read().splitlines()

    def since(self, mark):
        return self.lines()[mark:]

    def wait_for(self, pattern, mark, timeout=None):
        if timeout is None:
            timeout = self.log_timeout
        end = time.time() + timeout
        while time.time() < end:
            for line in self.since(mark):
                if re.search(pattern, line):
                    return line
            time.sleep(0.05)
        return None

    def quit(self):
        try:
            self.command("quit")
        except OSError:
            pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        self.log.close()
        if os.environ.get("KEEP_E2E_HOME") is None:
            shutil.rmtree(self.home, ignore_errors=True)
