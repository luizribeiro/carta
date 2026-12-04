#!/usr/bin/env python3
"""Exercise responsive draft preview for a large synthetic editor buffer."""

import argparse
from pathlib import Path
import tempfile

from terminal_smoke import (
    EDITOR_MARKER,
    ENTER_SCREEN,
    LEAVE_SCREEN,
    create_fixture,
    expect_editor_return,
    smoke,
)


INDEX = "Carta · Inbox · 2 threads"
COMPOSE = "Carta · Compose · one"
SUBJECT = "Synthetic large draft"
EDITED_SUBJECT = "Updated synthetic large draft"
TOP = "First visible line of the draft"
EDITED_TOP = "Updated first visible line of the draft"
LONG_LINE = "Start of the long physical line"
TIMEOUT = 3


def install_editor(work):
    (work / "editor.py").write_text(
        f"""from pathlib import Path
import sys

draft = Path(sys.argv[1])
edited = Path("editor-called").exists()
with draft.open(encoding="utf-8") as original:
    assert original.readline() == "From: one@example.test\\n"
    if edited:
        original.readline()
        assert original.readline() == "Subject: {SUBJECT}\\n"

subject, top = ({EDITED_SUBJECT!r}, {EDITED_TOP!r}) if edited else ({SUBJECT!r}, {TOP!r})
with draft.open("w", encoding="utf-8") as output:
    output.write(f"From: one@example.test\\nTo: fixture@example.test\\nSubject: {{subject}}\\n\\n{{top}}\\n")
    for index in range(32):
        output.write(f"Numbered draft line {{index:02d}}\\n")
    output.write({LONG_LINE!r} + " " + ("x" * (8 * 1024 * 1024)) + "\\n")
Path("editor-called").touch()
print({EDITOR_MARKER!r}, flush=True)
""",
        encoding="utf-8",
    )


def exercise_preview(terminal, down_key):
    def press(keys, *visible):
        start = len(terminal.output)
        terminal.send(keys)
        terminal.expect(*visible, after=start, timeout=TIMEOUT)
        return start

    terminal.expect(ENTER_SCREEN, INDEX)
    start = len(terminal.output)
    terminal.send("c")
    expect_editor_return(terminal, start, subject=SUBJECT, body=TOP)

    start = len(terminal.output)
    terminal.resize(116, 28)
    terminal.expect(COMPOSE, SUBJECT, "Numbered draft line 19", after=start, timeout=TIMEOUT)

    press(down_key * 24, LONG_LINE)
    press("k" * 24, SUBJECT, TOP)
    press("\x1b[<65;6;10M", "Numbered draft line 22")
    press("\x1b[<64;6;10M", SUBJECT, TOP)

    start = len(terminal.output)
    terminal.send("e")
    expect_editor_return(terminal, start, subject=EDITED_SUBJECT, body=EDITED_TOP)

    press("q", INDEX, "Draft retained")
    start = press("c", COMPOSE, EDITED_SUBJECT, EDITED_TOP)
    if LEAVE_SCREEN in terminal.output[start:]:
        raise AssertionError("Opening the retained draft relaunched the editor")

    press("d", "Type discard to close the draft editor")
    press("discard\r", INDEX)
    press("q", LEAVE_SCREEN)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--down-key", default="j", help="generated binding for scrolling down")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-draft-preview-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work, compose=True)
        install_editor(work)
        smoke(binary, work, profile, env,
              lambda terminal: exercise_preview(terminal, args.down_key), writable=True)
    print("Carta large draft preview PTY smoke test passed")


if __name__ == "__main__":
    main()
