#!/usr/bin/env python3
"""Exercise the first reader preview before a stalled Notmuch body arrives."""

import argparse
from functools import partial
from pathlib import Path
import tempfile
import time

from terminal_smoke import (
    DECOY_BODY,
    DECOY_SUBJECT,
    ENTER_SCREEN,
    FIRST_BODY,
    LEAVE_SCREEN,
    SECOND_BODY,
    THREAD_SUBJECT,
    create_fixture,
    expect_count,
    notmuch_calls,
    return_to_index,
    smoke,
    wait_notmuch_call,
    watch_for_late_results,
    watch_notmuch,
)


FIRST_QUERY = 'id:"first@example.test"'
INDEX = "Carta · Inbox · 2 threads"
PREVIEW = (
    "Carta · Message",
    f"Subject: {THREAD_SUBJECT}",
    "From: Fixture Sender <fixture@example.test>",
    "To: one@example.test",
    "Date:",
    "Message 1/2",
    "Loading body…",
)


def begin_preview(terminal, open_key, log):
    terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT, THREAD_SUBJECT)
    start = len(terminal.output)
    begin = len(notmuch_calls(log))
    terminal.send("j" + open_key)
    wait_notmuch_call(log, "show", FIRST_QUERY, begin)
    terminal.expect(*PREVIEW, after=start, timeout=3)
    if FIRST_BODY.encode() in terminal.output[start:]:
        raise AssertionError("The first body was painted before the fixture released it")
    return start


def release_abandoned_body(terminal, work, start):
    (work / "release-body").touch()
    watch_for_late_results(terminal, time.monotonic() + 1)
    if FIRST_BODY.encode() in terminal.output[start:]:
        raise AssertionError("The first body repainted after its preview was abandoned")


def quit_index(terminal):
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_arrival(terminal, work, open_key, log):
    begin_preview(terminal, open_key, log)
    start = len(terminal.output)
    (work / "release-body").touch()
    terminal.expect(FIRST_BODY, after=start, timeout=3)
    return_to_index(terminal)
    quit_index(terminal)


def exercise_next_message(terminal, work, open_key, log, env):
    opening = begin_preview(terminal, open_key, log)
    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(*PREVIEW, after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("n")
    terminal.expect("Message 2/2", "To: two@example.test", SECOND_BODY, after=start, timeout=3)
    expect_count(env, "id:second@example.test AND tag:unread", 0)
    release_abandoned_body(terminal, work, opening)
    expect_count(env, "id:first@example.test AND tag:unread", 1)

    start = len(terminal.output)
    terminal.resize(110, 28)
    terminal.expect("Carta · Message", "Message 2/2", SECOND_BODY, after=start)
    return_to_index(terminal)
    quit_index(terminal)


def exercise_cancel(terminal, work, open_key, log, key):
    opening = begin_preview(terminal, open_key, log)
    start = len(terminal.output)
    terminal.send(key)
    terminal.expect(INDEX, after=start, timeout=3)
    release_abandoned_body(terminal, work, opening)

    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(INDEX, DECOY_SUBJECT, THREAD_SUBJECT, after=start, timeout=3)
    quit_index(terminal)


def exercise_adjacent_thread(terminal, work, open_key, log):
    opening = begin_preview(terminal, open_key, log)
    start = len(terminal.output)
    terminal.send("k")
    terminal.expect(f"Subject: {DECOY_SUBJECT}", "Message 1/1", DECOY_BODY, after=start, timeout=3)
    release_abandoned_body(terminal, work, opening)

    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect("Carta · Message", f"Subject: {DECOY_SUBJECT}", DECOY_BODY, after=start)
    return_to_index(terminal)
    quit_index(terminal)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    scenarios = [
        ("arrival", exercise_arrival),
        ("next", exercise_next_message),
        ("escape", partial(exercise_cancel, key="\x1b")),
        ("back", partial(exercise_cancel, key="q")),
        ("adjacent", exercise_adjacent_thread),
    ]
    for name, scenario in scenarios:
        with tempfile.TemporaryDirectory(prefix=f"carta-smoke-preview-{name}-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work)
            launch_env, log = watch_notmuch(work, env, hold_body=FIRST_QUERY)
            if name == "next":
                scenario = partial(scenario, env=env)
            smoke(
                binary, work, profile, launch_env,
                lambda terminal: scenario(terminal, work, args.open_key, log),
                writable=(name == "next"),
            )
    print("Carta reader preview PTY smoke test passed")


if __name__ == "__main__":
    main()
