#!/usr/bin/env python3
"""Exercise saving attachments while Notmuch is paused."""

import argparse
from pathlib import Path
import tempfile

from calendar_preview_smoke import (
    ATTACHMENTS,
    BODY,
    INDEX,
    TIMED,
    TIMED_NAME,
    create_calendar_fixture,
    open_attachments,
    wait_for_extraction,
)
from terminal_smoke import LEAVE_SCREEN, smoke


def submit_save(terminal, name, save_key):
    start = len(terminal.output)
    terminal.send(save_key)
    terminal.expect(f"Save attachment to path: {TIMED_NAME}", after=start)
    start = len(terminal.output)
    terminal.send("\x7f" * len(TIMED_NAME) + name + "\r")
    return start


def exercise_save(terminal, open_key, work, *, collision, save_key):
    open_attachments(terminal, open_key)
    name = "export.ics"
    output = work / name
    existing_bytes = b"Existing file contents\n"
    started = submit_save(terminal, name, save_key)
    try:
        terminal.expect("Saving attachment…", after=started, timeout=3)
        wait_for_extraction(work)
        start = len(terminal.output)
        terminal.resize(115, 28)
        terminal.expect(ATTACHMENTS, TIMED_NAME, "Saving attachment…", after=start, timeout=3)

        start = len(terminal.output)
        terminal.send("q")
        terminal.expect("Carta · Message", BODY, after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("q")
        terminal.expect(INDEX, after=start, timeout=3)
        if output.exists():
            raise AssertionError("The destination appeared before Notmuch returned the attachment")
        start = len(terminal.output)
        terminal.send("q")
        terminal.expect("File save is still running", after=start, timeout=3)
        if collision:
            output.write_bytes(existing_bytes)
        start = len(terminal.output)
    finally:
        (work / "release-calendar-part").touch()

    terminal.expect("File exists" if collision else f"Saved {name}", after=start)
    if output.read_bytes() != (existing_bytes if collision else TIMED):
        raise AssertionError("The save did not preserve the expected destination contents")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_save_source(terminal, open_key, work):
    open_attachments(terminal, open_key)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Message", BODY, after=start)
    start = len(terminal.output)
    terminal.send("s")
    terminal.expect("Save message to path:", after=start)
    start = len(terminal.output)
    terminal.send("source.eml\r")
    terminal.expect("Saved source.eml", after=start)
    original = work / "mail" / "one" / "Inbox" / "new" / "calendar"
    if (work / "source.eml").read_bytes() != original.read_bytes():
        raise AssertionError("The message export changed the original source")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(INDEX, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    parser.add_argument("--attachment-save-key", default="s", help="generated key for Save attachment")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-raw-save-") as directory:
        work = Path(directory)
        profile, env = create_calendar_fixture(work, gated=False)
        smoke(
            binary, work, profile, env,
            lambda terminal: exercise_save_source(terminal, args.open_key, work),
            writable=False,
        )
    for collision in (False, True):
        with tempfile.TemporaryDirectory(prefix="carta-smoke-attachment-io-") as directory:
            work = Path(directory)
            profile, env = create_calendar_fixture(work, gated=True)

            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_save(
                    terminal, args.open_key, work, collision=collision,
                    save_key=args.attachment_save_key,
                ),
                writable=False,
            )
    print("Carta attachment I/O PTY smoke test passed")


if __name__ == "__main__":
    main()
