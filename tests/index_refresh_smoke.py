#!/usr/bin/env python3
"""Exercise explicit reindexing, draft indexing, and mailbox discovery in a PTY."""

import argparse
from email import policy
from email.parser import BytesParser
import os
from pathlib import Path
import shutil
import sys
import tempfile
import time

from terminal_smoke import (
    COMPOSE_BODY,
    COMPOSE_SUBJECT,
    DECOY_SUBJECT,
    ENTER_SCREEN,
    FIRST_BODY,
    LEAVE_SCREEN,
    SECOND_BODY,
    THREAD_SUBJECT,
    create_fixture,
    create_maildir,
    expect_count,
    expect_editor_return,
    notmuch_calls,
    open_thread,
    return_to_index,
    smoke,
    wait_notmuch_call,
    watch_for_late_results,
    watch_notmuch,
    write_message,
)


INBOX = "Carta · Inbox · 2 threads"
PHYSICAL_ONE = "Carta · one · Inbox · 2 threads"
PHYSICAL_TWO = "Carta · two · Inbox · 1 threads"
PAGER = "Carta · Message"
INDEXING = "Reindexing mail…"
ERROR = "Fixture background reindex failed"
REFRESH_ERROR = "Fixture mailbox search failed after reindex"
NEW_SUBJECT = "Mail discovered by explicit reindex"


def wrap_notmuch(work, env, *, fail, fail_refresh=False):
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
with Path("notmuch-calls").open("a", encoding="utf-8") as calls:
    print(json.dumps(args), file=calls)
if "new" in args:
    Path("reindex-waiting").touch()
    deadline = time.monotonic() + 15
    while not Path("release-reindex").exists():
        if time.monotonic() >= deadline:
            raise SystemExit("Indexing fixture did not receive release marker")
        time.sleep(0.02)
    if {fail!r}:
        print({ERROR!r}, file=sys.stderr)
        raise SystemExit(23)
    if {fail_refresh!r}:
        subprocess.run([{real_notmuch!r}, *args], check=True)
        Path("reindex-finished").touch()
        raise SystemExit(0)
if "search" in args and "--output=summary" in args and Path("reindex-finished").exists():
    print({REFRESH_ERROR!r}, file=sys.stderr)
    raise SystemExit(24)
os.execv({real_notmuch!r}, [{real_notmuch!r}, *args])
""",
        encoding="utf-8",
    )
    wrapper.chmod(0o700)
    return dict(env, PATH=f"{bin_dir}{os.pathsep}{env['PATH']}"), work / "notmuch-calls"


def wait_for_reindex(work):
    deadline = time.monotonic() + 3
    while not (work / "reindex-waiting").exists():
        if time.monotonic() >= deadline:
            raise AssertionError("Notmuch did not reach the gated reindex")
        time.sleep(0.02)


def verify_write_order(log, expected):
    writes = [
        "reindex" if "new" in call else "tag"
        for call in notmuch_calls(log)
        if "new" in call or "tag" in call
    ]
    if writes != expected:
        raise AssertionError(f"Expected Notmuch writes {expected!r}, got {writes!r}")


def quit_fullscreen(terminal, started):
    if LEAVE_SCREEN in terminal.output[started:] or ENTER_SCREEN in terminal.output[started:]:
        raise AssertionError("Background reindexing handed off the terminal")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_refresh(terminal, open_key, work, env, log, *, fail, fail_refresh=False):
    terminal.expect(ENTER_SCREEN, INBOX)
    start = len(terminal.output)
    terminal.resize(180, 27)
    terminal.expect(INBOX, after=start)
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect(PHYSICAL_TWO, after=start)

    started = len(terminal.output)
    terminal.send("$")
    try:
        terminal.expect(INDEXING, after=started, timeout=3)
        wait_for_reindex(work)
        write_message(
            work / "mail" / "one" / "Inbox", "unindexed", "one@example.test",
            NEW_SUBJECT, 8, "This mail is visible only after Notmuch reindexes.",
        )
        start = len(terminal.output)
        terminal.send("$")
        terminal.expect("Mail indexing already running", after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("e")
        terminal.expect("Mail indexing is running", after=start, timeout=3)
        verify_write_order(log, ["reindex"])

        if not (fail or fail_refresh):
            start = len(terminal.output)
            terminal.send("gG")
            terminal.expect(PHYSICAL_ONE, DECOY_SUBJECT, after=start, timeout=3)
            start = len(terminal.output)
            terminal.send("j" + open_key)
            terminal.expect(PAGER, FIRST_BODY, after=start, timeout=3)
            start = len(terminal.output)
            terminal.resize(178, 28)
            terminal.expect(PAGER, FIRST_BODY, INDEXING, after=start, timeout=3)
            expect_count(env, "id:first@example.test AND tag:unread", 1)
            verify_write_order(log, ["reindex"])

        expect_count(env, "id:unindexed@example.test", 0)
        completed = len(terminal.output)
    finally:
        (work / "release-reindex").touch()

    if fail:
        terminal.expect("Could not reindex mail", ERROR, after=completed)
        expect_count(env, "id:unindexed@example.test", 0)
        verify_write_order(log, ["reindex"])
    elif fail_refresh:
        terminal.expect("Index updated, but the mailbox could not be refreshed", REFRESH_ERROR, after=completed)
        if b"Mailbox refreshed" in terminal.output[completed:]:
            raise AssertionError("A failed mailbox query reported a successful refresh")
        expect_count(env, "id:unindexed@example.test", 1)
        verify_write_order(log, ["reindex"])
    else:
        terminal.expect("Mailbox refreshed", after=completed)
        expect_count(env, "id:unindexed@example.test", 1)
        expect_count(env, "id:first@example.test AND tag:unread", 0)
        verify_write_order(log, ["reindex", "tag"])
        start = len(terminal.output)
        terminal.resize(176, 29)
        terminal.expect(PAGER, FIRST_BODY, after=start)
        start = len(terminal.output)
        terminal.send("q")
        terminal.expect("Carta · one · Inbox · 3 threads", NEW_SUBJECT, after=start)
    quit_fullscreen(terminal, started)


def saved_draft(work):
    folder = work / "mail" / "one" / "Drafts"
    copies = [*folder.glob("new/*"), *folder.glob("cur/*")]
    if len(copies) != 1:
        raise AssertionError(f"Expected one persisted draft, found {copies!r}")
    payload = copies[0].read_bytes()
    message = BytesParser(policy=policy.default).parsebytes(payload)
    body = message.get_body(preferencelist=("plain",))
    if message["Subject"] != COMPOSE_SUBJECT or body is None or COMPOSE_BODY not in body.get_content():
        raise AssertionError("The persisted draft lost the edited subject or body")
    return copies[0], payload


def exercise_draft(terminal, work, env, log, *, fail):
    terminal.expect(ENTER_SCREEN, INBOX)
    start = len(terminal.output)
    terminal.resize(180, 27)
    terminal.expect(INBOX, after=start)
    start = len(terminal.output)
    terminal.send("c")
    expect_editor_return(terminal, start)
    started = len(terminal.output)
    terminal.send("p")
    try:
        terminal.expect(INBOX, INDEXING, after=started, timeout=3)
        wait_for_reindex(work)
        draft = saved_draft(work)
        expect_count(env, 'folder:"one/Drafts"', 0)
        start = len(terminal.output)
        terminal.send("gd")
        terminal.expect("Carta · Drafts · 0 threads", after=start, timeout=3)
        start = len(terminal.output)
        terminal.resize(178, 28)
        terminal.expect("Carta · Drafts · 0 threads", INDEXING, after=start, timeout=3)
        completed = len(terminal.output)
    finally:
        (work / "release-reindex").touch()

    if fail:
        terminal.expect("Draft saved, but reindexing failed", ERROR, after=completed)
        expect_count(env, 'folder:"one/Drafts"', 0)
    else:
        terminal.expect("Draft saved", "Carta · Drafts · 1 threads", COMPOSE_SUBJECT, after=completed)
        expect_count(env, 'folder:"one/Drafts"', 1)
    if saved_draft(work) != draft:
        raise AssertionError("Reindexing changed the saved draft")
    verify_write_order(log, ["reindex"])
    quit_fullscreen(terminal, started)


def exercise_folder_discovery(terminal, open_key, work, log, query):
    folder = "New Research"
    terminal.expect(ENTER_SCREEN, INBOX, THREAD_SUBJECT)
    terminal.send("j")
    open_thread(terminal, open_key)

    calls = len(notmuch_calls(log))
    started = len(terminal.output)
    terminal.send("n")
    try:
        terminal.expect("Message 2/2", "Loading body…", after=started, timeout=3)
        wait_notmuch_call(log, "show", query, calls)
        create_maildir(work / "mail" / folder)
        terminal.send("gf")
        terminal.expect("Carta · Mailboxes", folder, after=started, timeout=3)
    finally:
        (work / "release-body").touch()

    watch_for_late_results(terminal, time.monotonic() + 1)
    if SECOND_BODY.encode() in terminal.output[started:]:
        raise AssertionError("The previous reader result painted over the folder chooser")
    start = len(terminal.output)
    terminal.resize(114, 27)
    terminal.expect("Carta · Mailboxes", folder, after=start)
    start = len(terminal.output)
    terminal.send("/")
    terminal.expect("Filter mailboxes", after=start)
    terminal.send(f"{folder}\r")
    start = len(terminal.output)
    terminal.send("\r")
    terminal.expect(f"Carta · {folder} · 0 threads", after=start)

    start = len(terminal.output)
    terminal.send("gi")
    terminal.expect(INBOX, after=start)
    terminal.send("j")
    open_thread(terminal, open_key)
    start = len(terminal.output)
    terminal.send("n")
    terminal.expect("Message 2/2", SECOND_BODY, after=start)
    return_to_index(terminal)
    verify_write_order(log, [])
    quit_fullscreen(terminal, started)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    for draft in (False, True):
        for fail in (False, True):
            with tempfile.TemporaryDirectory(prefix="carta-smoke-index-") as directory:
                work = Path(directory)
                profile, env = create_fixture(work, archive=not draft, compose=draft, outbound=draft)
                launch_env, log = wrap_notmuch(work, env, fail=fail)

                def scenario(terminal):
                    if draft:
                        exercise_draft(terminal, work, env, log, fail=fail)
                    else:
                        exercise_refresh(terminal, args.open_key, work, env, log, fail=fail)

                smoke(binary, work, profile, launch_env, scenario, writable=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-refresh-query-failure-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work, archive=True)
        launch_env, log = wrap_notmuch(work, env, fail=False, fail_refresh=True)
        smoke(
            binary, work, profile, launch_env,
            lambda terminal: exercise_refresh(
                terminal, args.open_key, work, env, log, fail=False, fail_refresh=True,
            ),
            writable=True,
        )
    with tempfile.TemporaryDirectory(prefix="carta-smoke-folder-discovery-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work)
        query = 'id:"second@example.test"'
        launch_env, log = watch_notmuch(work, env, hold_body=query)
        smoke(
            binary, work, profile, launch_env,
            lambda terminal: exercise_folder_discovery(terminal, args.open_key, work, log, query),
            writable=False,
        )
    print("Carta background reindex and folder discovery PTY smoke tests passed")


if __name__ == "__main__":
    main()
