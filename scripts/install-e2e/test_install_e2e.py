"""Run the real install.sh in a clean Ubuntu container.

The build tools are stand-ins, so a run takes seconds and needs no network: cargo writes a
placeholder bolo binary, and gsettings, cc, cmake and the clipboard and sound tools are
no-ops. pkg-config only finds the libraries marked installed, apt-get marks them, and cargo
fails like the real build when OpenSSL is missing, as it is on a clean Ubuntu. Everything
else is the installer as a user runs it.

    python3 -m unittest discover -s scripts/install-e2e -v

Without docker the tests skip, unless BOLO_REQUIRE_DOCKER=1 (set in CI) makes that a failure.
"""

import os
from pathlib import Path
import shutil
import subprocess
import unittest


ROOT = Path(__file__).resolve().parents[2]
IMAGE = "ubuntu:24.04"

# Stand-ins for the build toolchain and desktop tools, written into a PATH directory.
CONTAINER_SCRIPT = r"""
set -eu
mkdir -p /stub /pc /work/repo/scripts
for tool in cc cmake wl-copy xclip paplay gsettings; do
    printf '#!/bin/sh\nexit 0\n' > "/stub/$tool"
done
touch /pc/alsa ${PRESENT_PC:-}
cat > /stub/pkg-config <<'EOF'
#!/bin/sh
[ "$1" = "--exists" ] && [ -e "/pc/$2" ]
EOF
[ -n "${NO_SUDO:-}" ] || cat > /stub/sudo <<'EOF'
#!/bin/sh
while [ "${1#-}" != "$1" ]; do shift; done
exec "$@"
EOF
cat > /stub/apt-get <<'EOF'
#!/bin/sh
[ "$1" = "update" ] && exit 0
[ "$1" = "install" ] && [ "$2" = "-y" ] || { echo "unexpected apt-get $*" >&2; exit 1; }
shift 2
echo "$*" >> /apt-installed
for pkg in "$@"; do
    [ "$pkg" = "libssl-dev" ] && touch /pc/openssl
done
exit 0
EOF
cat > /stub/cargo <<'EOF'
#!/bin/sh
[ "$*" = "build --release" ] || { echo "unexpected cargo $*" >&2; exit 1; }
echo "stub cargo build ran"
pkg-config --exists openssl || {
    echo "error: failed to run custom build command for \`openssl-sys\`" >&2
    echo "Could not find openssl via pkg-config" >&2
    exit 101
}
mkdir -p target/release
printf '#!/bin/sh\nexit 0\n' > target/release/bolo
chmod 755 target/release/bolo
EOF
chmod 755 /stub/*
cp /src/install.sh /src/config.toml /work/repo/
cp -R /src/assets /work/repo/
cp /src/scripts/install-hotkey.sh /src/scripts/bolo.service /src/scripts/bolo-settings.desktop \
    /work/repo/scripts/
mkdir -p "$HOME"
if [ -n "${BOLO_RUNNING:-}" ]; then
    mkdir -p "$HOME/.local/bin"
    cp /usr/bin/sleep "$HOME/.local/bin/bolo"
    "$HOME/.local/bin/bolo" 300 &
fi
cd /work/repo
PATH="/stub:$PATH" LIBCLANG_PATH=/stub ./install.sh </dev/null
test -x "$HOME/.local/bin/bolo"
cmp target/release/bolo "$HOME/.local/bin/bolo"
test -f "$HOME/.config/bolo/config.toml"
echo "apt-get installed: $(cat /apt-installed 2>/dev/null)"
"""


def docker_problem():
    if shutil.which("docker") is None:
        return "docker is not installed"
    info = subprocess.run(["docker", "info"], capture_output=True, text=True)
    if info.returncode != 0:
        detail = info.stderr.strip().splitlines()
        return "the docker daemon is not reachable" + (f": {detail[-1]}" if detail else "")
    return None


class CleanLinuxInstallTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        problem = docker_problem()
        if problem is None:
            return
        if os.environ.get("BOLO_REQUIRE_DOCKER") == "1":
            raise RuntimeError(f"BOLO_REQUIRE_DOCKER=1 but {problem}")
        raise unittest.SkipTest(f"skipping the clean-container install tests: {problem}")

    def install(self, desktop, present_pc=(), sudo=True, running=False):
        env = ["env", "-u", "XDG_CURRENT_DESKTOP", "HOME=/home/tester"]
        if not sudo:
            env.append("NO_SUDO=1")
        if present_pc:
            env.append("PRESENT_PC=" + " ".join(f"/pc/{name}" for name in present_pc))
        if desktop is not None:
            env.append(f"XDG_CURRENT_DESKTOP={desktop}")
        if running:
            env.append("BOLO_RUNNING=1")
        return subprocess.run(
            [
                "docker", "run", "--rm", "--network", "none",
                "-v", f"{ROOT}:/src:ro",
                IMAGE, *env, "bash", "-c", CONTAINER_SCRIPT,
            ],
            capture_output=True,
            text=True,
            timeout=300,
        )

    def assert_installed(self, result):
        output = f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        self.assertEqual(result.returncode, 0, output)
        self.assertNotIn("unbound variable", result.stderr, output)
        self.assertIn("Bolo is installed and ready on Linux!", result.stdout, output)

    def test_installs_openssl_headers_on_clean_ubuntu(self):
        result = self.install(None)
        self.assert_installed(result)
        self.assertIn("Missing Linux system packages: libssl-dev", result.stdout)
        self.assertIn("apt-get installed: libssl-dev", result.stdout)

    def test_skips_apt_when_openssl_headers_are_present(self):
        result = self.install(None, present_pc=("openssl",))
        self.assert_installed(result)
        self.assertNotIn("Missing Linux system packages", result.stdout)
        self.assertIn("apt-get installed: \n", result.stdout)

    def test_requires_openssl_headers_without_sudo(self):
        result = self.install(None, sudo=False)
        output = f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        self.assertNotEqual(result.returncode, 0, output)
        self.assertIn(
            "Missing libssl-dev and no sudo - ask an administrator to run: "
            "sudo apt-get install libssl-dev",
            result.stdout,
            output,
        )
        self.assertNotIn("Building Bolo", result.stdout, output)
        self.assertNotIn("stub cargo build ran", result.stdout, output)

    def test_installs_when_no_desktop_is_set(self):
        result = self.install(None)
        self.assert_installed(result)
        self.assertNotIn("Registering GNOME hotkeys", result.stdout)

    def test_registers_hotkeys_on_gnome(self):
        for desktop in ("GNOME", "ubuntu:GNOME"):
            with self.subTest(desktop=desktop):
                result = self.install(desktop)
                self.assert_installed(result)
                self.assertIn("Registering GNOME hotkeys", result.stdout)

    def test_skips_hotkeys_on_other_desktops(self):
        result = self.install("XFCE")
        self.assert_installed(result)
        self.assertNotIn("Registering GNOME hotkeys", result.stdout)

    def test_updates_while_bolo_is_running(self):
        self.assert_installed(self.install(None, running=True))


if __name__ == "__main__":
    unittest.main()
