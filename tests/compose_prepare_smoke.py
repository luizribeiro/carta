#!/usr/bin/env python3
"""Exercise reply preparation and Pager forwarding in a PTY."""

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
    EDITOR_MARKER,
    ENTER_SCREEN,
    FIRST_BODY,
    LEAVE_SCREEN,
    THREAD_SUBJECT,
    create_fixture,
    expect_count,
    expect_editor_return,
    open_thread,
    smoke,
    watch_for_late_results,
)


INDEX = "Carta · Inbox · 2 threads"
PAGER = "Carta · Message"
PREPARING = "Preparing draft… · Esc cancels"
CANCELLED = "Draft preparation cancelled"
WAITING_FOR_MARK = "Waiting for Notmuch to finish marking read… · Esc cancels"


def gate_notmuch(work, env, *, hold_mark=False):
    real_notmuch = shutil.which("notmuch", path=env["PATH"])
    if real_notmuch is None:
        raise RuntimeError("notmuch is required for the PTY fixture")
    bin_dir = work / "bin"
    bin_dir.mkdir()
    wrapper = bin_dir / "notmuch"
    wrapper.write_text(
        f"""#!{sys.executable}
import os
from pathlib import Path
import sys
import time

args = sys.argv[1:]
if Path("deny-notmuch").exists():
    Path("unexpected-notmuch").write_text(repr(args))
    raise SystemExit("Unexpected Notmuch call while forwarding from the Pager")
gate = None
if "reply" in args:
    gate = "reply"
elif {hold_mark!r} and "tag" in args and "-unread" in args:
    gate = "mark"
if gate:
    Path(f"{{gate}}-waiting").touch()
    deadline = time.monotonic() + 10
    while not Path(f"release-{{gate}}").exists():
        if time.monotonic() >= deadline:
            raise SystemExit(f"Timed out waiting to release {{gate}}")
        time.sleep(0.02)
os.execv({real_notmuch!r}, [{real_notmuch!r}, *args])
""",
        encoding="utf-8",
    )
    wrapper.chmod(0o700)
    return dict(env, PATH=f"{bin_dir}{os.pathsep}{env['PATH']}")


def capture_editor_input(work):
    editor = work / "editor.py"
    script = editor.read_text(encoding="utf-8")
    read_draft = "original = draft.read_text()\n"
    if read_draft not in script:
        raise AssertionError("Could not locate the fixture editor's draft input")
    editor.write_text(
        script.replace(
            read_draft,
            read_draft + 'Path("prepared-draft.eml").write_bytes(draft.read_bytes())\n',
            1,
        ),
        encoding="utf-8",
    )


def wait_for_marker(work, name):
    deadline = time.monotonic() + 3
    while not (work / name).exists():
        if time.monotonic() >= deadline:
            raise AssertionError(f"Fixture did not produce {name}")
        time.sleep(0.02)


def editor_input(work):
    if (work / "editor-calls").read_text().splitlines() != ["edited"]:
        raise AssertionError("Expected exactly one editor launch")
    return (work / "prepared-draft.eml").read_bytes()


def verify_reply(work):
    original = editor_input(work)
    message = BytesParser(policy=policy.default).parsebytes(original)
    body = message.get_body(preferencelist=("plain",))
    if (
        message["Subject"] != f"Re: {THREAD_SUBJECT}"
        or message["From"].addresses[0].addr_spec != "one@example.test"
        or message["To"].addresses[0].addr_spec != "fixture@example.test"
        or message["In-Reply-To"] != "<first@example.test>"
        or body is None
        or f"> {FIRST_BODY}" not in body.get_content()
    ):
        raise AssertionError(f"The editor received the wrong reply draft: {original!r}")


def discard_and_quit(terminal):
    start = len(terminal.output)
    terminal.send("d")
    terminal.expect("Type discard to close the draft editor", after=start)
    start = len(terminal.output)
    terminal.send("discard\r")
    terminal.expect(PAGER, "Editor session discarded", after=start)
    start = len(terminal.output)
    terminal.send("qq")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_cancel_and_retry(terminal, work, open_key, reply_key):
    terminal.expect(ENTER_SCREEN, INDEX)
    terminal.send("j")
    open_thread(terminal, open_key)

    started = len(terminal.output)
    terminal.send(reply_key)
    try:
        terminal.expect(PREPARING, after=started, timeout=3)
        wait_for_marker(work, "reply-waiting")

        start = len(terminal.output)
        terminal.resize(116, 28)
        terminal.expect(PAGER, FIRST_BODY, PREPARING, after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("\x04" * 3)
        terminal.expect("Reader body row 20", after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("\x1b")
        terminal.expect(CANCELLED, after=start, timeout=3)
    finally:
        (work / "release-reply").touch()

    watch_for_late_results(terminal, time.monotonic() + 1)
    if (
        LEAVE_SCREEN in terminal.output[started:]
        or EDITOR_MARKER.encode() in terminal.output[started:]
        or (work / "prepared-draft.eml").exists()
    ):
        raise AssertionError("Cancelled reply preparation handed off to the editor")

    start = len(terminal.output)
    terminal.send(reply_key)
    expect_editor_return(terminal, start)
    verify_reply(work)
    discard_and_quit(terminal)


def exercise_reply_behind_mark(terminal, work, open_key, reply_key):
    terminal.expect(ENTER_SCREEN, INDEX)
    terminal.send("j")
    try:
        open_thread(terminal, open_key)
        terminal.expect("Marking read…", timeout=3)
        wait_for_marker(work, "mark-waiting")
        started = len(terminal.output)
        terminal.send(reply_key)
        terminal.expect(WAITING_FOR_MARK, after=started, timeout=3)
        start = len(terminal.output)
        terminal.resize(116, 28)
        terminal.expect(PAGER, FIRST_BODY, WAITING_FOR_MARK, after=start, timeout=3)
        if (work / "reply-waiting").exists():
            raise AssertionError("Reply preparation bypassed the pending read mark")
        start = len(terminal.output)
        (work / "release-mark").touch()
        wait_for_marker(work, "reply-waiting")
        terminal.expect(PREPARING, after=start, timeout=3)
    finally:
        (work / "release-mark").touch()
        (work / "release-reply").touch()

    expect_editor_return(terminal, started)
    verify_reply(work)
    discard_and_quit(terminal)


def exercise_forward_displayed_body(terminal, work, env, open_key, forward_key):
    terminal.expect(ENTER_SCREEN, INDEX)
    terminal.send("j")
    open_thread(terminal, open_key)
    expect_count(env, "id:first@example.test AND tag:unread", 0)
    inbox = work / "mail" / "one" / "Inbox"
    sources = [*inbox.glob("new/first*"), *inbox.glob("cur/first*")]
    if len(sources) != 1:
        raise AssertionError(f"Expected one source message, found {sources!r}")
    (work / "deny-notmuch").touch()
    sources[0].unlink()

    start = len(terminal.output)
    terminal.send(forward_key)
    expect_editor_return(terminal, start)
    original = editor_input(work)
    message = BytesParser(policy=policy.default).parsebytes(original)
    body = message.get_body(preferencelist=("plain",))
    if (
        message["Subject"] != f"Fwd: {THREAD_SUBJECT}"
        or body is None
        or "---------- Forwarded message ----------" not in body.get_content()
        or FIRST_BODY not in body.get_content()
    ):
        raise AssertionError(f"The editor did not receive the displayed body: {original!r}")
    unexpected_call = work / "unexpected-notmuch"
    if unexpected_call.exists():
        raise AssertionError(f"Forwarding called Notmuch: {unexpected_call.read_text()}")
    (work / "deny-notmuch").unlink()
    discard_and_quit(terminal)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    parser.add_argument("--reply-key", default="r", help="generated key binding for Reply")
    parser.add_argument("--forward-key", default="f", help="generated key binding for Forward")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    for hold_mark, scenario in (
        (False, exercise_cancel_and_retry),
        (True, exercise_reply_behind_mark),
    ):
        with tempfile.TemporaryDirectory(prefix="carta-smoke-compose-prepare-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, compose=True, outbound=True, reader=True)
            capture_editor_input(work)
            env = gate_notmuch(work, env, hold_mark=hold_mark)
            smoke(
                binary, work, profile, env,
                lambda terminal: scenario(terminal, work, args.open_key, args.reply_key),
                writable=True,
            )
    with tempfile.TemporaryDirectory(prefix="carta-smoke-forward-displayed-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work, compose=True, outbound=True)
        capture_editor_input(work)
        smoke(
            binary, work, profile, gate_notmuch(work, env),
            lambda terminal: exercise_forward_displayed_body(
                terminal, work, env, args.open_key, args.forward_key,
            ),
            writable=True,
        )
    print("Carta draft preparation PTY smoke tests passed")


if __name__ == "__main__":
    main()
