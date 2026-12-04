#!/usr/bin/env python3
"""Exercise background saves and opening outgoing attachment snapshots."""

import argparse
import json
import os
from pathlib import Path
import sys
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
from terminal_smoke import ENTER_SCREEN, LEAVE_SCREEN, create_fixture, expect_editor_return, smoke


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


def create_draft_viewer_fixture(work):
    profile, env = create_fixture(work, compose=True, outbound=True)
    bin_dir = work / "bin"
    bin_dir.mkdir()
    viewer = bin_dir / ("open" if sys.platform == "darwin" else "xdg-open")
    viewer.write_text(
        f"""#!{sys.executable}
import json
from pathlib import Path
import stat
import sys

path = Path(sys.argv[1])
Path("viewer-output").write_bytes(path.read_bytes())
Path("viewer-info").write_text(json.dumps({{
    "path": str(path),
    "file_mode": stat.S_IMODE(path.stat().st_mode),
    "directory_mode": stat.S_IMODE(path.parent.stat().st_mode),
}}), encoding="utf-8")
print("Draft attachment viewer ran", flush=True)
""",
        encoding="utf-8",
    )
    viewer.chmod(0o700)
    return profile, dict(env, PATH=f"{bin_dir}{os.pathsep}{env['PATH']}")


def exercise_draft_viewer(terminal, work, open_key):
    inbox = "Carta · Inbox · 2 threads"
    manager = "Carta · Draft attachments"
    viewer_marker = b"Draft attachment viewer ran"
    attachment = work / "outgoing snapshot.bin"
    original = b"Original attachment\x00\xff\r\n"
    attachment.write_bytes(original)
    (work / "other.bin").write_bytes(b"Other attachment")

    def press(keys, *visible):
        start = len(terminal.output)
        terminal.send(keys)
        terminal.expect(*visible, after=start)

    terminal.expect(ENTER_SCREEN, inbox)
    start = len(terminal.output)
    terminal.send("c")
    expect_editor_return(terminal, start)
    press("a", "Attach file")
    press("other.bin\r", "Attachments: 1")
    press("a", "Attach file")
    press(f"{attachment.name}\r", "Attachments: 2")
    row = f"Attachment 2: {attachment.name}"
    press("v", manager, "Attachment 1: other.bin", row)
    attachment.write_bytes(b"Replacement bytes")
    for keys in (f"j{open_key}", "\r"):
        start = len(terminal.output)
        terminal.send(keys)
        terminal.expect(LEAVE_SCREEN, viewer_marker, ENTER_SCREEN, after=start)
        leave = terminal.output.index(LEAVE_SCREEN, start)
        launched = terminal.output.index(viewer_marker, start)
        enter = terminal.output.index(ENTER_SCREEN, start)
        if not leave < launched < enter:
            raise AssertionError("The draft attachment viewer did not run between fullscreen sessions")
        terminal.expect(manager, row, after=enter)
        if (work / "viewer-output").read_bytes() != original:
            raise AssertionError("The viewer did not receive the original attachment snapshot")
        metadata = json.loads((work / "viewer-info").read_text(encoding="utf-8"))
        viewed = Path(metadata["path"])
        if viewed.name != attachment.name or viewed.resolve() == attachment:
            raise AssertionError("The viewer did not receive a temporary copy with the attachment name")
        if metadata["file_mode"] != 0o600 or metadata["directory_mode"] != 0o700:
            raise AssertionError("The temporary attachment was not private")
        attachment.unlink(missing_ok=True)

    press("x", f"Removed attachment {attachment.name}", "Attachment 1: other.bin")
    press("q", "Carta · Compose · one", "Attachments: 1")
    press("p", "Draft saved", inbox)
    press("q", LEAVE_SCREEN)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    parser.add_argument("--attachment-save-key", default="s", help="generated key for Save attachment")
    parser.add_argument("--draft-open-key", default="o", help="generated key for Open draft attachment")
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
    with tempfile.TemporaryDirectory(prefix="carta-smoke-draft-viewer-") as directory:
        work = Path(directory)
        profile, env = create_draft_viewer_fixture(work)
        smoke(
            binary, work, profile, env,
            lambda terminal: exercise_draft_viewer(terminal, work, args.draft_open_key),
            writable=True,
        )
    print("Carta attachment I/O PTY smoke test passed")


if __name__ == "__main__":
    main()
