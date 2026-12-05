#!/usr/bin/env python3
"""Exercise the background triage writer and its ordering with pending moves."""

import argparse
import os
from pathlib import Path
import shutil
import sys
import tempfile
import time

from terminal_smoke import (
    DECOY_BODY,
    DECOY_SUBJECT,
    DUPLICATE_BODY,
    ENTER_SCREEN,
    FIRST_BODY,
    LEAVE_SCREEN,
    SECOND_BODY,
    THREAD_SUBJECT,
    create_fixture,
    expect_count,
    move_snapshot,
    notmuch_calls,
    scoped_move_tag,
    smoke,
)


INDEX = "Carta · Inbox · 2 threads"
ONE = "Carta · one · Inbox · 2 threads"
TWO = "Carta · two · Inbox · 1 threads"
PAGER = "Carta · Message"
UPDATING = "Updating tags…"
DECOY = "id:decoy@example.test"
FIRST = "id:first@example.test"
SECOND = "id:second@example.test"
ARCHIVE = scoped_move_tag("one/Inbox", "to-archive")
TRASH = scoped_move_tag("two/Inbox", "to-trash")
FAILURE = "Fixture Notmuch tag update refused"


def watch_tags(work, env, *, fail=False, hold_headers=False):
    real_notmuch = shutil.which("notmuch", path=env["PATH"])
    bin_dir = work / "bin"
    bin_dir.mkdir()
    wrapper = bin_dir / "notmuch"
    wrapper.write_text(
        f"""#!{sys.executable}
import json
import os
from pathlib import Path
import subprocess
import sys
import time

args = sys.argv[1:]
command = [{real_notmuch!r}, *args]
with Path("notmuch-calls").open("a", encoding="utf-8") as calls:
    print(json.dumps(args), file=calls)

def wait_for_release(name):
    release = Path(name)
    deadline = time.monotonic() + 15
    while not release.exists():
        if time.monotonic() >= deadline:
            raise SystemExit(f"Triage fixture did not receive {{name}}")
        time.sleep(0.02)

failure = {fail!r}
target = "+spam-review" if failure or {hold_headers!r} else "+{ARCHIVE}"
waiting = Path("tags-waiting")
if "tag" in args and target in args and not waiting.exists():
    waiting.touch()
    wait_for_release("release-tags")
    if failure:
        print({FAILURE!r}, file=sys.stderr)
        raise SystemExit(23)
if {hold_headers!r} and all(arg in args for arg in ("show", "--body=false", "--entire-thread=true")):
    snapshot = subprocess.run(command, capture_output=True, check=True)
    assert snapshot.stdout.count(b'"unread"') == 2, snapshot.stdout
    Path("headers-captured").touch()
    wait_for_release("release-headers")
    sys.stdout.buffer.write(snapshot.stdout)
else:
    os.execv(command[0], command)
""",
        encoding="utf-8",
    )
    wrapper.chmod(0o700)
    return dict(env, PATH=f"{bin_dir}{os.pathsep}{env['PATH']}"), work / "notmuch-calls"


def wait_for_marker(work, name):
    deadline = time.monotonic() + 3
    while not (work / name).exists():
        if time.monotonic() >= deadline:
            raise AssertionError(f"Notmuch did not create the {name} marker")
        time.sleep(0.02)


def quit_fullscreen(terminal, started):
    if ENTER_SCREEN in terminal.output[started:] or LEAVE_SCREEN in terminal.output[started:]:
        raise AssertionError("Background triage handed off the terminal")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def contents_in(work, env, query, folder):
    files, _ = move_snapshot(env, query)
    target = work / "mail" / folder
    return [payload for path, payload in files.items() if path.parent.parent == target]


def exercise_background_triage(terminal, open_key, work, env, log):
    terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT)
    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect(ONE, after=start)
    start = len(terminal.output)
    terminal.send("j" + open_key)
    terminal.expect(PAGER, FIRST_BODY, after=start)
    expect_count(env, f"{FIRST} AND tag:unread", 0)
    start = len(terminal.output)
    terminal.send("n")
    terminal.expect(DUPLICATE_BODY, after=start)
    expect_count(env, f"{SECOND} AND tag:unread", 0)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(ONE, after=start)
    start = len(terminal.output)
    terminal.send("k" + open_key)
    terminal.expect(PAGER, DECOY_BODY, after=start)
    expect_count(env, f"{DECOY} AND tag:unread", 0)

    decoy = contents_in(work, env, DECOY, "one/Inbox")
    duplicate_one = contents_in(work, env, SECOND, "one/Inbox")
    duplicate_two = contents_in(work, env, SECOND, "two/Inbox")
    if not (len(decoy) == len(duplicate_one) == len(duplicate_two) == 1):
        raise AssertionError("The fixture did not index all three physical copies")

    before = len(notmuch_calls(log))
    started = len(terminal.output)
    terminal.send("e")
    try:
        terminal.expect(UPDATING, after=started, timeout=3)
        wait_for_marker(work, "tags-waiting")
        start = len(terminal.output)
        terminal.resize(112, 27)
        terminal.expect(PAGER, DECOY_BODY, UPDATING, after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("j")
        terminal.expect(DUPLICATE_BODY, after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("q")
        terminal.expect(ONE, after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("gP")
        terminal.expect(TWO, THREAD_SUBJECT, after=start, timeout=3)
        terminal.send("#")
        start = len(terminal.output)
        terminal.send("A")
        terminal.expect("Applying pending moves…", after=start, timeout=3)

        expect_count(env, f"tag:{ARCHIVE} OR tag:{TRASH}", 0)
        calls = notmuch_calls(log)[before:]
        if any("new" in call or f"+{TRASH}" in call for call in calls):
            raise AssertionError("A queued operation overtook the blocked archive tag")
        completed = len(terminal.output)
    finally:
        (work / "release-tags").touch()

    terminal.expect("Pending moves applied", "Carta · Inbox · 1 threads", after=completed)
    calls = notmuch_calls(log)[before:]
    archive = next(index for index, call in enumerate(calls) if f"+{ARCHIVE}" in call)
    trash = next(index for index, call in enumerate(calls) if f"+{TRASH}" in call)
    reindex = next(index for index, call in enumerate(calls) if "new" in call)
    if not archive < trash < reindex:
        raise AssertionError(f"Queued tag updates and apply ran out of order: {calls!r}")
    if contents_in(work, env, DECOY, "one/Archive") != decoy:
        raise AssertionError("Archive did not move the message selected before the read and navigation")
    if contents_in(work, env, SECOND, "two/Trash") != duplicate_two:
        raise AssertionError("Trash did not move the selected account's physical copy")
    if contents_in(work, env, SECOND, "one/Inbox") != duplicate_one:
        raise AssertionError("Trash changed the copy in the other account")
    expect_count(env, f'{DECOY} AND folder:"one/Inbox"', 0)
    expect_count(env, f'{SECOND} AND folder:"two/Inbox"', 0)
    expect_count(env, f'{FIRST} AND folder:"one/Inbox"', 1)
    expect_count(env, f"tag:{ARCHIVE} OR tag:{TRASH}", 0)
    quit_fullscreen(terminal, started)


def exercise_failed_tags(terminal, work, env):
    terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT)
    start = len(terminal.output)
    terminal.resize(220, 27)
    terminal.expect(INDEX, after=start)
    started = len(terminal.output)
    terminal.send("!")
    try:
        terminal.expect(UPDATING, after=started, timeout=3)
        wait_for_marker(work, "tags-waiting")
        expect_count(env, f"{DECOY} AND tag:unread", 1)
        completed = len(terminal.output)
    finally:
        (work / "release-tags").touch()
    terminal.expect("Could not update tags", FAILURE, after=completed)
    expect_count(env, f"{DECOY} AND tag:unread", 1)
    expect_count(env, f"{DECOY} AND tag:spam-review", 0)

    start = len(terminal.output)
    terminal.send("!")
    terminal.expect("[spam review]", after=start)
    expect_count(env, f"{DECOY} AND tag:spam-review", 1)
    expect_count(env, f"{DECOY} AND tag:unread", 0)
    terminal.send("U")
    expect_count(env, f"{SECOND} AND tag:unread", 0, terminal=terminal)
    expect_count(env, f"{DECOY} AND tag:unread", 0)
    terminal.send("k")
    terminal.send("U")
    expect_count(env, f"{DECOY} AND tag:unread", 1, terminal=terminal)
    expect_count(env, f"{DECOY} AND tag:spam-review", 1)
    expect_count(env, f"{FIRST} AND tag:unread", 1)
    expect_count(env, f"{SECOND} AND tag:unread", 0)
    start = len(terminal.output)
    terminal.send("gu")
    terminal.expect("Carta · Unread · 2 threads", after=start)
    quit_fullscreen(terminal, started)


def exercise_stale_headers(terminal, open_key, work, env):
    terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT, THREAD_SUBJECT)
    started = len(terminal.output)
    terminal.send("jxX!")
    try:
        terminal.expect(UPDATING, after=started, timeout=3)
        wait_for_marker(work, "tags-waiting")
        opening = len(terminal.output)
        terminal.send(open_key)
        wait_for_marker(work, "headers-captured")
        terminal.expect(PAGER, "Loading body…", after=opening)

        start = len(terminal.output)
        (work / "release-tags").touch()
        terminal.expect("[spam review]", after=start, timeout=3)
        for query in (FIRST, SECOND):
            expect_count(env, f"{query} AND tag:spam-review", 1)
            expect_count(env, f"{query} AND tag:unread", 0)
        opened = len(terminal.output)
    finally:
        (work / "release-tags").touch()
        (work / "release-headers").touch()

    terminal.expect("Message 2/2", SECOND_BODY, after=opened)
    if FIRST_BODY.encode() in terminal.output[opened:]:
        raise AssertionError("Opening the thread preferred an obsolete unread message")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(INDEX, after=start)
    quit_fullscreen(terminal, started)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    for fail in (False, True):
        with tempfile.TemporaryDirectory(prefix="carta-smoke-triage-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, archive=True, duplicate=not fail, trash=True)
            # Use only the explicit routes in this fixture. The archive hook in
            # terminal_smoke expects a different message and destination.
            profile.write_text(
                "".join(
                    line for line in profile.read_text().splitlines(keepends=True)
                    if not line.startswith("move_command = ")
                )
            )
            launch_env, log = watch_tags(work, env, fail=fail)

            def scenario(terminal):
                if fail:
                    exercise_failed_tags(terminal, work, env)
                else:
                    exercise_background_triage(terminal, args.open_key, work, env, log)

            smoke(binary, work, profile, launch_env, scenario, writable=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-triage-headers-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work)
        launch_env, _ = watch_tags(work, env, hold_headers=True)
        smoke(
            binary, work, profile, launch_env,
            lambda terminal: exercise_stale_headers(terminal, args.open_key, work, env),
            writable=True,
        )
    print("Carta background triage PTY smoke test passed")


if __name__ == "__main__":
    main()
