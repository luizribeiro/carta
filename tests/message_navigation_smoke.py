#!/usr/bin/env python3
"""Exercise Pager key repeats while Notmuch headers and bodies are stalled."""

import argparse
from pathlib import Path
import subprocess
import tempfile
import time

from reader_preview_smoke import expect_body_cancelled, wait_for_held_body
from terminal_smoke import (
    DECOY_BODY,
    DECOY_SUBJECT,
    ENTER_SCREEN,
    FIRST_BODY,
    LEAVE_SCREEN,
    THREAD_SUBJECT,
    create_fixture,
    notmuch_calls,
    notmuch_json,
    smoke,
    wait_notmuch_call,
    watch_for_late_results,
    watch_notmuch,
    write_message,
)


INDEX = "Carta · Inbox · 3 threads"
OLDER_SUBJECT = "Oldest navigation fixture"
OLDER_BODY = "Body of the oldest navigation fixture"
LOADING = "Loading body…"


def repeat_key(char):
    # Kitty's CSI-u event type 2 is a key repeat.
    return f"\x1b[{ord(char)};1:2u"


def exercise_navigation(terminal, work, log, middle_thread, open_key):
    def press(keys, *visible):
        start = len(terminal.output)
        terminal.send(keys)
        terminal.expect(*visible, after=start, timeout=3)
        return start

    terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT, THREAD_SUBJECT, OLDER_SUBJECT)
    press(open_key, f"Subject: {DECOY_SUBJECT}", LOADING)
    first_pid = wait_for_held_body(work, "release-decoy")

    begin = len(notmuch_calls(log))
    pending = press(repeat_key("j"), f"Subject: {THREAD_SUBJECT}")
    wait_notmuch_call(log, "show", middle_thread, begin)
    start = len(terminal.output)
    terminal.resize(104, 26)
    terminal.expect(f"Subject: {THREAD_SUBJECT}", LOADING, after=start, timeout=3)
    press(repeat_key("j"), f"Subject: {OLDER_SUBJECT}")
    expect_body_cancelled(first_pid)
    oldest_pid = wait_for_held_body(work, "release-older")

    press(repeat_key("k") * 2, f"Subject: {DECOY_SUBJECT}")
    expect_body_cancelled(oldest_pid)
    (work / "release-older").touch()
    watch_for_late_results(terminal, time.monotonic() + 0.2)
    if any(body.encode() in terminal.output[pending:] for body in (FIRST_BODY, OLDER_BODY, DECOY_BODY)):
        raise AssertionError("An abandoned or unreleased body appeared after key repeats")

    start = len(terminal.output)
    (work / "release-decoy").touch()
    terminal.expect(DECOY_BODY, after=start, timeout=3)
    press("q", INDEX)
    press("q", LEAVE_SCREEN)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-navigation-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work)
        write_message(
            work / "mail" / "one" / "Inbox", "older", "one@example.test",
            OLDER_SUBJECT, 1, OLDER_BODY, date="31 Dec 2024 12:00:00 +0000",
        )
        subprocess.run(
            ["notmuch", "new", "--no-hooks"], env=env, check=True, capture_output=True, timeout=5,
        )
        thread, = notmuch_json(env, "threads", "id:first@example.test")
        middle_thread = f"thread:{thread}"
        launch_env, log = watch_notmuch(
            work, env, delay_show=middle_thread,
            hold_body={
                'id:"decoy@example.test"': "release-decoy",
                'id:"older@example.test"': "release-older",
            },
        )
        smoke(
            binary, work, profile, launch_env,
            lambda terminal: exercise_navigation(terminal, work, log, middle_thread, args.open_key),
            writable=False,
        )
    print("Carta message navigation PTY smoke test passed")


if __name__ == "__main__":
    main()
