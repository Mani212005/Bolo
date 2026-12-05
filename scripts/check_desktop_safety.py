"""Verify that automated desktop checks leave the developer's session alone."""

import argparse
import ast
from pathlib import Path
import re
import sys


ROOT = Path(__file__).resolve().parents[1]
SHUTDOWN_ALIASES = {"exit", "quit", "stop"}
ACTIVATION = re.compile(
    r'decl="AppKit\.[^"]*\.NS(?:Running)?Application(?: extension)?'
    r'\.activate(?:IgnoringOtherApps)?[("@]'
)


def is_bolo(executable):
    if isinstance(executable, ast.Constant) and isinstance(executable.value, str):
        return Path(executable.value).name == "bolo"
    if isinstance(executable, ast.Name):
        return executable.id.lower() == "bolo"
    return isinstance(executable, ast.Attribute) and executable.attr.lower() == "bolo"


def check_e2e_commands():
    for path in sorted((ROOT / "scripts").glob("*-e2e/*.py")):
        for node in ast.walk(ast.parse(path.read_text(encoding="utf-8"), filename=str(path))):
            if not isinstance(node, (ast.List, ast.Tuple)) or len(node.elts) < 2:
                continue
            executable, subcommand = node.elts[:2]
            if (
                is_bolo(executable)
                and isinstance(subcommand, ast.Constant)
                and isinstance(subcommand.value, str)
                and subcommand.value in SHUTDOWN_ALIASES
            ):
                yield (
                    f"{path.relative_to(ROOT)}:{node.lineno}: use quit on the private "
                    f"daemon socket. The bolo {subcommand.value} CLI kills desktop helpers."
                )


def check_pill(compiler_ast):
    if ACTIVATION.search(compiler_ast):
        yield "BoloPill must never activate an application or steal keyboard focus."
    if '.StyleMask.nonactivatingPanel"' not in compiler_ast:
        yield "BoloPill must create its panel with the nonactivatingPanel style."
    floating = compiler_ast.find(".NSPanel.isFloatingPanel@")
    level = compiler_ast.find(".NSWindow.level@")
    if not 0 <= floating < level:
        yield "Set isFloatingPanel before assigning the recording panel's window level."


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--pill-ast", type=Path)
    args = parser.parse_args()
    errors = list(check_e2e_commands())
    if args.pill_ast:
        errors.extend(check_pill(args.pill_ast.read_text(encoding="utf-8")))
    for error in errors:
        print(error, file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(main())
