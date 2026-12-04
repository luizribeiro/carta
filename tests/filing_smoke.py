#!/usr/bin/env python3
"""Exercise preparation, direct filing, and reindexing in a PTY."""

import argparse
import os
from pathlib import Path
import shutil
import sys
import tempfile
import time

from terminal_smoke import (
    DECOY_SUBJECT,
    ENTER_SCREEN,
    FIRST_BODY,
    LEAVE_SCREEN,
    THREAD_SUBJECT,
    create_fixture,
    expect_count,
    move_snapshot,
    notmuch_calls,
    smoke,
    wait_notmuch_call,
    watch_notmuch,
)


INBOX_ONE = "Carta · one · Inbox · 2 threads"
INBOX_TWO = "Carta · two · Inbox · 1 threads"
CHOOSER = "Carta · Move to folder"
PREPARING = "Preparing messages to move…"
INDEXING = "Indexing moved messages…"
DESTINATION = "Projects"
SECOND = "id:second@example.test"


def wrap_notmuch(work, env, *, fail_reindex):
    real_notmuch = shutil.which("notmuch", path=env["PATH"])
    bin_dir = work / "bin"
    bin_dir.mkdir()
    log = work / "notmuch-calls"
    wrapper = bin_dir / "notmuch"
    wrapper.write_text(
        f"""#!{sys.executable}
import json
import os
from pathlib import Path
import sys
import time

def wait_for(release):
    deadline = time.monotonic() + 15
    while not release.exists():
        if time.monotonic() >= deadline:
            raise SystemExit(f"Filing fixture did not receive {{release}}")
        time.sleep(0.02)

args = sys.argv[1:]
with Path("notmuch-calls").open("a", encoding="utf-8") as calls:
    print(json.dumps(args), file=calls)
if "search" in args and "--output=files" in args and not {fail_reindex!r}:
    for lookup in ("lookup", "batch-lookup"):
        waiting = Path(f"{{lookup}}-waiting")
        if not waiting.exists():
            waiting.touch()
            wait_for(Path(f"release-{{lookup}}"))
            break
if "new" in args:
    if {fail_reindex!r}:
        print("Fixture filing reindex failure", file=sys.stderr)
        raise SystemExit(23)
    Path("reindex-waiting").touch()
    wait_for(Path("release-reindex"))
os.execv({real_notmuch!r}, [{real_notmuch!r}, *args])
""",
        encoding="utf-8",
    )
    wrapper.chmod(0o700)
    return dict(env, PATH=f"{bin_dir}{os.pathsep}{env['PATH']}"), log


def wait_for_marker(path):
    deadline = time.monotonic() + 3
    while not path.exists():
        if time.monotonic() >= deadline:
            raise AssertionError(f"Notmuch did not reach {path.name}")
        time.sleep(0.02)


def open_second_inbox(terminal):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads", THREAD_SUBJECT)
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect(INBOX_TWO, THREAD_SUBJECT, after=start)


def choose_projects(terminal):
    start = len(terminal.output)
    terminal.send("/")
    terminal.expect("Filter mailboxes", after=start)
    start = len(terminal.output)
    terminal.send(f"{DESTINATION}\r")
    terminal.expect(DESTINATION, after=start)


def destination_files(work):
    return {
        path: path.read_bytes()
        for subdir in ("cur", "new")
        for path in (work / "mail" / DESTINATION / subdir).iterdir()
    }


def verify_moves(work, moved, retained):
    deposited = destination_files(work)
    existing = {
        path: content for path, content in retained.items()
        if path.parent.parent == work / "mail" / DESTINATION
    }
    if sorted(deposited.values()) != sorted([*moved.values(), *existing.values()]):
        raise AssertionError(f"Unexpected files in the destination: {list(deposited)}")
    if any(path.exists() for path in moved):
        raise AssertionError("A selected file remains in its source mailbox")
    if any(path.read_bytes() != payload for path, payload in retained.items()):
        raise AssertionError("Direct filing changed an unselected physical copy")


def assert_fullscreen(terminal, start):
    if LEAVE_SCREEN in terminal.output[start:] or ENTER_SCREEN in terminal.output[start:]:
        raise AssertionError("Direct filing handed off the terminal")


def quit_index(terminal):
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_background_filing(terminal, work, env, log):
    files, _ = move_snapshot(env, "*")
    moved = {
        path: content for path, content in files.items()
        if path.parent.parent == work / "mail" / "one" / "Inbox"
    }
    retained = {path: content for path, content in files.items() if path not in moved}
    if len(moved) != 3 or len(retained) != 2:
        raise AssertionError(f"Unexpected filing fixture inventory: {list(files)}")

    open_second_inbox(terminal)
    started = len(terminal.output)
    before_prepare = len(notmuch_calls(log))
    terminal.send("l")
    try:
        terminal.expect(PREPARING, after=started, timeout=3)
        wait_for_marker(work / "lookup-waiting")
        start = len(terminal.output)
        terminal.resize(114, 27)
        terminal.expect(INBOX_TWO, THREAD_SUBJECT, PREPARING, after=start, timeout=3)

        start = len(terminal.output)
        terminal.send("\x1b")
        terminal.expect("Filing preparation cancelled", after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("gG")
        terminal.expect(INBOX_ONE, DECOY_SUBJECT, after=start, timeout=3)

        start = len(terminal.output)
        terminal.send("xjxX")
        terminal.expect("Next triage command applies to 2 selected threads", after=start)
        start = len(terminal.output)
        terminal.send("l")
        terminal.expect(PREPARING, after=start, timeout=3)
        wait_for_marker(work / "batch-lookup-waiting")
        start = len(terminal.output)
        terminal.send("l")
        terminal.resize(116, 28)
        terminal.expect(INBOX_ONE, PREPARING, after=start, timeout=3)
        if CHOOSER.encode() in terminal.output[started:]:
            raise AssertionError("The folder chooser opened before its source files were pinned")
    finally:
        (work / "release-lookup").touch()
        (work / "release-batch-lookup").touch()

    terminal.expect(CHOOSER, DESTINATION, after=started)
    calls = notmuch_calls(log)[before_prepare:]
    if any("show" in call and "--body=false" not in call for call in calls):
        raise AssertionError(f"Filing preparation loaded full message bodies: {calls!r}")
    choose_projects(terminal)
    original_destination = destination_files(work)
    changed = next(path for path in moved if path.name.startswith("decoy"))
    pinned = work / "pinned-maildir-source"
    changed.rename(pinned)
    changed.write_bytes(b"Fixture replacement for a selected message.\n")
    try:
        start = len(terminal.output)
        terminal.send("\r")
        terminal.expect("selected Maildir file changed before filing", after=start)
        if destination_files(work) != original_destination or any(not path.exists() for path in moved):
            raise AssertionError("A move started before all selected sources were validated")
    finally:
        pinned.replace(changed)

    start = len(terminal.output)
    terminal.send("\r")
    try:
        terminal.expect(INDEXING, after=start, timeout=3)
        wait_for_marker(work / "reindex-waiting")
        verify_moves(work, moved, retained)
        start = len(terminal.output)
        terminal.resize(118, 28)
        terminal.expect(CHOOSER, INDEXING, after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("\r")
        terminal.expect("Filing already running", after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("q")
        terminal.expect(INBOX_ONE, after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("gP")
        terminal.expect(INBOX_TWO, after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("e")
        terminal.expect("Filing is running", after=start, timeout=3)
        calls = notmuch_calls(log)[before_prepare:]
        if sum("new" in call for call in calls) != 1 or any("tag" in call for call in calls):
            raise AssertionError(f"A competing write reached Notmuch while filing: {calls!r}")
        start = len(terminal.output)
    finally:
        (work / "release-reindex").touch()

    terminal.expect("Moved to Projects", after=start)
    start = len(terminal.output)
    terminal.resize(120, 29)
    terminal.expect(INBOX_TWO, after=start)
    expect_count(env, 'folder:"Projects"', 4)
    expect_count(env, f'{SECOND} AND folder:"two/Inbox"', 1)
    expect_count(env, f'{SECOND} AND folder:"one/Inbox"', 0)
    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect("Carta · one · Inbox · 0 threads", after=start)
    assert_fullscreen(terminal, started)
    quit_index(terminal)


def exercise_reindex_failure(terminal, work, env):
    original, _ = move_snapshot(env, "*")
    moved = {
        path: content for path, content in original.items()
        if path.parent.parent == work / "mail" / "two" / "Inbox"
    }
    retained = {path: content for path, content in original.items() if path not in moved}
    if len(moved) != 1 or len(retained) != 4:
        raise AssertionError(f"Unexpected duplicate copies: {list(original)}")

    open_second_inbox(terminal)
    start = len(terminal.output)
    terminal.resize(180, 27)
    terminal.expect(INBOX_TWO, after=start)
    started = len(terminal.output)
    terminal.send("l")
    terminal.expect(CHOOSER, DESTINATION, after=started)
    choose_projects(terminal)
    start = len(terminal.output)
    terminal.send("\r")
    terminal.expect("Moved to Projects, but reindexing failed", after=start)
    verify_moves(work, moved, retained)
    start = len(terminal.output)
    terminal.resize(178, 28)
    terminal.expect("Carta · two · Inbox", after=start)
    assert_fullscreen(terminal, started)
    quit_index(terminal)


def exercise_after_mark_read(terminal, open_key, work, log, query):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads", THREAD_SUBJECT)
    terminal.send("j" + open_key)
    terminal.expect("Carta · Message", FIRST_BODY, "Marking read…", timeout=3)
    wait_notmuch_call(log, "tag", query, 0)
    start = len(terminal.output)
    try:
        terminal.send("l")
        terminal.expect("Waiting for Notmuch to finish marking read…", after=start, timeout=3)
    finally:
        (work / "release-tag").touch()
    terminal.expect(CHOOSER, DESTINATION, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Message", FIRST_BODY, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Inbox · 2 threads", after=start)
    quit_index(terminal)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    for fail in (False, True):
        with tempfile.TemporaryDirectory(prefix="carta-smoke-filing-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, archive=True, duplicate=True, projects=True)
            launch_env, log = wrap_notmuch(work, env, fail_reindex=fail)

            def scenario(terminal):
                if fail:
                    exercise_reindex_failure(terminal, work, env)
                else:
                    exercise_background_filing(terminal, work, env, log)

            smoke(binary, work, profile, launch_env, scenario, writable=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-filing-after-read-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work, archive=True, projects=True)
        query = 'id:"first@example.test"'
        launch_env, log = watch_notmuch(work, env, hold_tag=query)
        smoke(
            binary, work, profile, launch_env,
            lambda terminal: exercise_after_mark_read(terminal, args.open_key, work, log, query),
            writable=True,
        )
    print("Carta direct filing PTY smoke test passed")


if __name__ == "__main__":
    main()
