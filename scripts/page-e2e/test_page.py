"""Uses the dashboard page (src/ui/app.html) in a browser without a window.

    python3 -m unittest discover -s scripts/page-e2e

Each check gets a fresh page and a stand-in for Bolo's server inside it. Bolo
itself is never started or asked. Needs Chrome or Chromium; CHROME names it.
"""
import html
import json
import os
import pathlib
import re
import shutil
import subprocess
import tempfile
import unittest

HERE = pathlib.Path(__file__).parent
PAGE = HERE.parent.parent / "src/ui/app.html"
CHROME = os.environ.get("CHROME") or next(
    filter(None, map(shutil.which, ("google-chrome", "chromium", "chromium-browser"))), None)
FAKE, CHECKS = ((HERE / name).read_text() for name in ("fake_server.js", "checks.js"))


@unittest.skipUnless(CHROME or os.environ.get("CI"), "needs Chrome")
class Page(unittest.TestCase):
    def check(self, name):
        page = PAGE.read_text().replace("<head>", f"<head><script>{FAKE}</script>", 1)
        page = page.replace("</body>", f"<script>{{const CHECK = {name!r};{CHECKS}}}</script></body>")
        with tempfile.TemporaryDirectory() as folder:
            file = pathlib.Path(folder, "page.html")
            file.write_text(page)
            shown = subprocess.run(
                [CHROME, "--headless", "--no-sandbox", "--disable-gpu", f"--user-data-dir={folder}/profile",
                 "--virtual-time-budget=60000", "--dump-dom", file.as_uri()],
                capture_output=True, text=True, timeout=120)
        found = re.search(r'data-wrong="([^"]*)"', shown.stdout)
        self.assertTrue(found, f"the check never finished: {shown.stderr[-2000:]}")
        self.assertEqual(json.loads(html.unescape(found[1])), [])


for name in re.findall(r"^  async (\w+)\(expect\)", CHECKS, re.M):
    setattr(Page, f"test_{name}", lambda self, name=name: self.check(name))


if __name__ == "__main__":
    unittest.main()
