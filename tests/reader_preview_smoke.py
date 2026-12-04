#!/usr/bin/env python3
"""Exercise reader navigation and cancellation while a Notmuch body is stalled."""

import argparse
from functools import partial
import os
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
SECOND_QUERY = 'id:"second@example.test"'
DECOY_QUERY = 'id:"decoy@example.test"'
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


def wait_for_held_body(work, release="release-body"):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        marker = next(work.glob(f"{release}.*"), None)
        if marker is not None:
            return int(marker.suffix[1:])
        time.sleep(0.02)
    raise AssertionError(f"The body command did not enter the {release} fixture gate")


def expect_body_cancelled(pid):
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        time.sleep(0.02)
    raise AssertionError(f"The abandoned body command {pid} was still running")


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
    abandoned_pid = wait_for_held_body(work)
    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(*PREVIEW, after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("n")
    terminal.expect("Message 2/2", "To: two@example.test", after=start, timeout=3)
    expect_body_cancelled(abandoned_pid)
    wait_for_held_body(work, "release-second-body")
    if SECOND_BODY.encode() in terminal.output[start:]:
        raise AssertionError("The second body was painted before the fixture released it")
    before_resize = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.resize(109, 27)
    terminal.expect("Loading body…", after=start, timeout=3)
    start = len(terminal.output)
    (work / "release-second-body").touch()
    terminal.expect(SECOND_BODY, after=start, timeout=3)
    if any("--part=0" in command for command in notmuch_calls(log)[before_resize:]):
        raise AssertionError("Resizing triggered another message body fetch")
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
    abandoned_pid = wait_for_held_body(work)
    start = len(terminal.output)
    terminal.send(key)
    terminal.expect(INDEX, after=start, timeout=3)
    expect_body_cancelled(abandoned_pid)
    release_abandoned_body(terminal, work, opening)

    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(INDEX, DECOY_SUBJECT, THREAD_SUBJECT, after=start, timeout=3)
    quit_index(terminal)


def exercise_adjacent_thread(terminal, work, open_key, log):
    opening = begin_preview(terminal, open_key, log)
    first_pid = wait_for_held_body(work)
    start = len(terminal.output)
    terminal.send("k")
    terminal.expect(
        f"Subject: {DECOY_SUBJECT}", "Message 1/1", "Loading body…", after=start, timeout=3,
    )
    expect_body_cancelled(first_pid)
    (work / f"release-body.{first_pid}").unlink()
    decoy_pid = wait_for_held_body(work, "release-decoy-body")

    start = len(terminal.output)
    terminal.send("j")
    terminal.expect(
        f"Subject: {THREAD_SUBJECT}", "Message 1/2", "Loading body…", after=start, timeout=3,
    )
    expect_body_cancelled(decoy_pid)
    (work / f"release-decoy-body.{decoy_pid}").unlink()
    first_pid = wait_for_held_body(work)

    start = len(terminal.output)
    terminal.send("kj" * 128 + "k")
    terminal.expect(
        f"Subject: {DECOY_SUBJECT}", "Message 1/1", "Loading body…", after=start, timeout=3,
    )
    expect_body_cancelled(first_pid)
    wait_for_held_body(work, "release-decoy-body")
    watch_for_late_results(terminal, time.monotonic() + 0.2)
    if any(body.encode() in terminal.output[opening:] for body in (FIRST_BODY, DECOY_BODY)):
        raise AssertionError("An unreleased or abandoned body appeared during thread navigation")

    start = len(terminal.output)
    (work / "release-decoy-body").touch()
    terminal.expect(DECOY_BODY, after=start, timeout=3)
    (work / "release-body").touch()
    watch_for_late_results(terminal, time.monotonic() + 0.2)
    if FIRST_BODY.encode() in terminal.output[opening:]:
        raise AssertionError("A stale body appeared after the final thread finished loading")
    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(f"Subject: {DECOY_SUBJECT}", DECOY_BODY, after=start, timeout=3)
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
            held_bodies = {FIRST_QUERY: "release-body"}
            if name == "next":
                scenario = partial(scenario, env=env)
                held_bodies[SECOND_QUERY] = "release-second-body"
            elif name == "adjacent":
                held_bodies[DECOY_QUERY] = "release-decoy-body"
            launch_env, log = watch_notmuch(work, env, hold_body=held_bodies)
            smoke(
                binary, work, profile, launch_env,
                lambda terminal: scenario(terminal, work, args.open_key, log),
                writable=(name == "next"),
            )
    print("Carta reader preview PTY smoke test passed")


if __name__ == "__main__":
    main()
