#!/usr/bin/env python3
"""Exercise retaining and retrying an edited draft after a failed save."""

import argparse
from pathlib import Path
import tempfile

from index_refresh_smoke import INDEXING, verify_write_order, wait_for_reindex, wrap_notmuch
from terminal_smoke import (
    ENTER_SCREEN,
    LEAVE_SCREEN,
    NEOMUTT_BIN_NAME,
    NEOMUTT_POSTPONE,
    NEOMUTT_SUBJECT,
    NEOMUTT_TEXT_NAME,
    create_neomutt_fixture,
    expect_draft_attachments,
    expect_editor_return,
    smoke,
    verify_neomutt_mime,
)


DRAFTS = "Carta · Drafts · 1 threads"
COMPOSE = "Carta · Compose · one"


def verify_draft_path(source):
    folder = source.parent.parent
    files = [path for subdir in ("new", "cur", "tmp") for path in (folder / subdir).iterdir()]
    if files != [source]:
        raise AssertionError(f"Expected exactly the original draft path, found {files!r}")


def exercise_retry(terminal, open_key, work, source, log):
    terminal.expect(ENTER_SCREEN, "Inbox")
    start = len(terminal.output)
    terminal.resize(170, 27)
    terminal.expect("Inbox", after=start)
    start = len(terminal.output)
    terminal.send("gd")
    terminal.expect(DRAFTS, after=start)
    start = len(terminal.output)
    terminal.send(open_key)
    expect_editor_return(terminal, start, subject=NEOMUTT_SUBJECT, body=NEOMUTT_POSTPONE)
    expect_draft_attachments(terminal, "v", NEOMUTT_TEXT_NAME, NEOMUTT_BIN_NAME)

    original = source.read_bytes()
    held = work / "pinned-draft"
    source.rename(held)
    source.write_bytes(original)
    replacement_inode = source.stat().st_ino
    if replacement_inode == held.stat().st_ino:
        raise AssertionError("The fixture did not substitute a different draft inode")
    started = len(terminal.output)
    try:
        terminal.send("p")
        terminal.expect(
            "Could not save draft. Draft retained", "selected Maildir file was replaced",
            after=started,
        )
        verify_draft_path(source)
        if source.stat().st_ino != replacement_inode or source.read_bytes() != original:
            raise AssertionError("A failed draft save overwrote the replacement")
        if held.read_bytes() != original:
            raise AssertionError("A failed draft save changed the pinned original")
        verify_write_order(log, [])
        start = len(terminal.output)
        terminal.resize(172, 28)
        terminal.expect(COMPOSE, NEOMUTT_POSTPONE, "Attachments: 2", after=start)
        expect_draft_attachments(terminal, "v", NEOMUTT_TEXT_NAME, NEOMUTT_BIN_NAME)
    finally:
        held.replace(source)

    start = len(terminal.output)
    terminal.send("p")
    try:
        terminal.expect(DRAFTS, INDEXING, after=start)
        wait_for_reindex(work)
        verify_draft_path(source)
        saved = source.read_bytes()
        verify_neomutt_mime(saved, NEOMUTT_POSTPONE)
        verify_write_order(log, ["reindex"])
        completed = len(terminal.output)
    finally:
        (work / "release-reindex").touch()
    terminal.expect("Draft saved", after=completed)
    verify_draft_path(source)
    if source.read_bytes() != saved:
        raise AssertionError("Reindexing changed the saved draft bytes")
    if (work / "editor-calls").read_text().splitlines() != ["edited"]:
        raise AssertionError("Retrying the draft save invoked the editor again")
    if LEAVE_SCREEN in terminal.output[started:] or ENTER_SCREEN in terminal.output[started:]:
        raise AssertionError("Draft save or indexing handed off the terminal")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-postpone-") as directory:
        work = Path(directory)
        profile, env, source = create_neomutt_fixture(work)
        launch_env, log = wrap_notmuch(work, env, fail=False)
        smoke(
            binary, work, profile, launch_env,
            lambda terminal: exercise_retry(terminal, args.open_key, work, source, log),
            writable=True,
        )
    print("Carta background draft save PTY smoke test passed")


if __name__ == "__main__":
    main()
