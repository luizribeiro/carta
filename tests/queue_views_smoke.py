#!/usr/bin/env python3
"""Exercise Pending moves and Spam review against a disposable Notmuch database."""

import argparse
from pathlib import Path
import subprocess
import tempfile

from terminal_smoke import (
    DECOY_BODY,
    DECOY_SUBJECT,
    ENTER_SCREEN,
    LEAVE_SCREEN,
    THREAD_SUBJECT,
    create_fixture,
    expect_count,
    scoped_move_tag,
    smoke,
)


INBOX = "Carta · Inbox · 2 threads"
PENDING = "Carta · Pending moves · 2 threads"
SPAM = "Carta · Spam review · 1 threads"
DECOY = "id:decoy@example.test"
SECOND = "id:second@example.test"
ARCHIVE = scoped_move_tag("one/Inbox", "to-archive")


def tag(env, query, *changes):
    subprocess.run(
        ["notmuch", "tag", *changes, "--", query],
        env=env, check=True, capture_output=True, timeout=5,
    )


def exercise_queues(terminal, env, open_key):
    def press(keys, *visible):
        start = len(terminal.output)
        terminal.send(keys)
        terminal.expect(*visible, after=start, timeout=3)

    terminal.expect(ENTER_SCREEN, INBOX, DECOY_SUBJECT, THREAD_SUBJECT)
    press("gm", PENDING)
    start = len(terminal.output)
    terminal.resize(116, 27)
    terminal.expect(PENDING, DECOY_SUBJECT, THREAD_SUBJECT, after=start, timeout=3)
    for key in ("e", "#", "!", "U", "l"):
        press(open_key, "Carta · Message", DECOY_BODY)
        press(key, "inspect")
        press("q", PENDING)
    press("xX", "Next triage command applies")
    press("#", "inspect")
    expect_count(env, f"{DECOY} AND tag:unread AND tag:{ARCHIVE} AND tag:spam-review", 1)
    expect_count(env, f"{SECOND} AND tag:unread AND tag:to-trash", 1)

    press("gi", INBOX)
    tag(env, DECOY, "+spam")
    expect_count(env, f"{DECOY} AND tag:inbox", 0)
    press("g!", SPAM)
    press(open_key, "Carta · Message", DECOY_BODY)
    press("q", SPAM)
    press("!", "Carta · Spam review · 0 threads")
    expect_count(env, f"{DECOY} AND tag:spam AND tag:spam-review", 0)
    expect_count(env, f"{DECOY} AND tag:spam AND tag:unread AND tag:{ARCHIVE}", 1)

    tag(env, DECOY, "-spam")
    press("gm", PENDING, DECOY_SUBJECT, THREAD_SUBJECT)
    press("A", "Pending moves applied")
    expect_count(env, f'{DECOY} AND folder:"one/Archive"', 1)
    expect_count(env, f'{SECOND} AND folder:"two/Trash"', 1)
    expect_count(env, f"tag:{ARCHIVE} OR tag:to-trash", 0)
    press("q", LEAVE_SCREEN)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-queues-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work, archive=True, trash=True)
        profile.write_text("".join(
            line for line in profile.read_text().splitlines(keepends=True)
            if not line.startswith("move_command = ")
        ))
        with Path(env["NOTMUCH_CONFIG"]).open("a", encoding="utf-8") as config:
            config.write("\n[search]\nexclude_tags=spam;\n")
        tag(env, DECOY, f"+{ARCHIVE}", "+spam-review")
        tag(env, SECOND, "+to-trash")
        smoke(
            binary, work, profile, env,
            lambda terminal: exercise_queues(terminal, env, args.open_key),
            writable=True,
        )
    print("Carta queue views PTY smoke test passed")


if __name__ == "__main__":
    main()
