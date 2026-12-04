#!/usr/bin/env python3
"""Exercise cancellable raw message reads and browser handoff in a synthetic PTY."""

import argparse
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile
import time

from reader_preview_smoke import expect_body_cancelled
from terminal_smoke import (
    DECOY_SUBJECT,
    ENTER_SCREEN,
    FIRST_BODY,
    LEAVE_SCREEN,
    THREAD_SUBJECT,
    create_fixture,
    expect_count,
    notmuch_calls,
    open_thread,
    return_to_index,
    smoke,
    wait_notmuch_call,
    watch_for_late_results,
    watch_notmuch,
)


INDEX = "Carta · Inbox · 2 threads"
PAGER = "Carta · Message"
RAW_LOADING = "Loading raw message… · Esc cancels"
BROWSER_LOADING = "Preparing message for browser… · Esc cancels"


def wrap_notmuch(work, env):
    real_notmuch = shutil.which("notmuch", path=env["PATH"])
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
work = Path({str(work)!r})
if ("--output=files" in args or "--format=raw" in args) and (work / "arm-raw").exists():
    pid = os.getpid()
    marker = work / f"query-{{pid}}"
    marker.write_text(args[-1], encoding="utf-8")
    marker.replace(work / f"held-{{pid}}")
    deadline = time.monotonic() + 10
    while not (work / f"release-{{pid}}").exists():
        if time.monotonic() >= deadline:
            raise SystemExit("raw fixture did not receive release marker")
        time.sleep(0.02)
os.execv({real_notmuch!r}, [{real_notmuch!r}, *args])
""",
        encoding="utf-8",
    )
    wrapper.chmod(0o700)
    return dict(env, PATH=f"{bin_dir}{os.pathsep}{env['PATH']}")


def configure_browser(work, profile):
    hook = work / "browser.py"
    hook.write_text(
        r"""from pathlib import Path
import sys

work = Path(sys.argv[1])
with (work / "browser-calls").open("ab") as log:
    log.write(b"launch\n")
capture = work / "browser-pending"
capture.write_bytes(sys.stdin.buffer.read())
capture.replace(work / "browser-stdin")
""",
        encoding="utf-8",
    )
    command = json.dumps([sys.executable, str(hook), str(work)])
    profile.write_text(
        f"browser_command = {command}\n" + profile.read_text(encoding="utf-8"),
        encoding="utf-8",
    )


def wait_for_path(find, description):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        if path := find():
            return path
        time.sleep(0.02)
    raise AssertionError(f"Timed out waiting for {description}")


def start_read(terminal, work, key, footer, identifier):
    previous = set(work.glob("held-*"))
    (work / "arm-raw").touch()
    start = len(terminal.output)
    terminal.send(key)
    terminal.expect(footer, after=start, timeout=3)
    marker = wait_for_path(
        lambda: next(iter(set(work.glob("held-*")) - previous), None),
        "the raw read fixture gate",
    )
    query = marker.read_text(encoding="utf-8")
    if query != f'id:"{identifier}@example.test"':
        raise AssertionError(f"Unexpected raw read query {query!r}")
    return int(marker.name.removeprefix("held-"))


def cancel_read(terminal, work, pid, key, footer):
    start = len(terminal.output)
    terminal.send(key)
    terminal.expect(footer, after=start, timeout=3)
    expect_body_cancelled(pid)
    (work / f"release-{pid}").touch()
    watch_for_late_results(terminal, time.monotonic() + 0.2)


def release_read(work, pid):
    (work / "arm-raw").unlink()
    (work / f"release-{pid}").touch()


def open_fixture_thread(terminal, open_key):
    terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT, THREAD_SUBJECT)
    terminal.send("j")
    open_thread(terminal, open_key)


def quit_index(terminal):
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_raw(terminal, work, args):
    open_fixture_thread(terminal, args.open_key)
    pid = start_read(terminal, work, args.raw_key, RAW_LOADING, "first")

    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(PAGER, FIRST_BODY, RAW_LOADING, after=start, timeout=3)
    cancel_read(terminal, work, pid, "\x1b", "Raw message load cancelled")

    pid = start_read(terminal, work, args.raw_key, RAW_LOADING, "first")
    cancel_read(terminal, work, pid, args.raw_key, "Raw message load cancelled")

    pid = start_read(terminal, work, args.raw_key, RAW_LOADING, "first")
    start = len(terminal.output)
    terminal.resize(110, 28)
    terminal.expect(PAGER, FIRST_BODY, RAW_LOADING, after=start, timeout=3)

    start = len(terminal.output)
    release_read(work, pid)
    terminal.expect("Message-ID: <first@example.test>", after=start, timeout=3)

    start = len(terminal.output)
    terminal.send(args.raw_key)
    terminal.expect(FIRST_BODY, after=start)
    return_to_index(terminal)
    quit_index(terminal)


def exercise_queued_raw(terminal, work, args, env, log):
    open_fixture_thread(terminal, args.open_key)
    terminal.expect("Marking read…", timeout=3)
    wait_notmuch_call(log, "tag", 'id:"first@example.test"', 0)

    start = len(terminal.output)
    terminal.send(args.raw_key)
    terminal.expect("Waiting for Notmuch to finish marking read…", after=start, timeout=3)

    start = len(terminal.output)
    terminal.send(args.raw_key)
    terminal.expect("Raw message load cancelled", after=start, timeout=3)
    (work / "release-tag").touch()
    expect_count(env, "id:first@example.test AND tag:unread", 0)
    watch_for_late_results(terminal, time.monotonic() + 0.5)

    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(PAGER, FIRST_BODY, after=start, timeout=3)
    return_to_index(terminal)
    quit_index(terminal)
    if any("--format=raw" in call for call in notmuch_calls(log)):
        raise AssertionError("The cancelled queued action fetched raw message bytes")


def browser_fixture_bytes(work, account, identifier):
    source = work / "mail" / account / "Inbox" / "new" / identifier
    with source.open("ab") as message:
        message.write(b"\r\nFixture raw bytes: \xff\r\n")
    return source.read_bytes()


def expect_browser_handoff(terminal, work, pid, expected, view):
    start = len(terminal.output)
    release_read(work, pid)
    launches = work / "browser-calls"
    capture = work / "browser-stdin"
    wait_for_path(lambda: capture if capture.exists() else None, "the browser hook capture")
    if launches.read_bytes() != b"launch\n":
        raise AssertionError("Expected exactly one browser hook invocation")
    if capture.read_bytes() != expected:
        raise AssertionError("Browser hook stdin did not match the original message bytes")
    terminal.expect(ENTER_SCREEN, *view, after=start, timeout=3)
    launches.unlink()
    capture.unlink()


def exercise_browser(terminal, work, args, *, from_index=False):
    if from_index:
        terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT, THREAD_SUBJECT)
        terminal.send("j")
        key, account, identifier = args.index_browser_key, "two", "second"
    else:
        open_fixture_thread(terminal, args.open_key)
        key, account, identifier = args.browser_key, "one", "first"

    expected = browser_fixture_bytes(work, account, identifier)
    pid = start_read(terminal, work, key, BROWSER_LOADING, identifier)

    start = len(terminal.output)
    terminal.resize(108, 27)
    view = (INDEX, THREAD_SUBJECT) if from_index else (PAGER, FIRST_BODY)
    terminal.expect(*view, BROWSER_LOADING, after=start, timeout=3)
    cancel_read(terminal, work, pid, "\x1b", "Browser open cancelled")

    if (work / "browser-calls").exists():
        raise AssertionError("Cancelling the raw read invoked the browser hook")

    pid = start_read(terminal, work, key, BROWSER_LOADING, identifier)
    expect_browser_handoff(terminal, work, pid, expected, view)

    if from_index:
        start = len(terminal.output)
        terminal.send("/")
        terminal.expect("Limit (Notmuch query)", after=start)
        start = len(terminal.output)
        terminal.send("id:first@example.test\r")
        limited = ("Carta · Inbox · 1 threads", THREAD_SUBJECT)
        terminal.expect(*limited, after=start)
        expected = browser_fixture_bytes(work, "one", "first")
        pid = start_read(terminal, work, key, BROWSER_LOADING, "first")
        expect_browser_handoff(terminal, work, pid, expected, limited)
    else:
        return_to_index(terminal)
    quit_index(terminal)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    parser.add_argument("--raw-key", default="`", help="generated key binding for Raw message")
    parser.add_argument("--browser-key", default="o", help="generated browser key in the Pager")
    parser.add_argument("--index-browser-key", default="O", help="generated browser key in the Index")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)

    with tempfile.TemporaryDirectory(prefix="carta-smoke-raw-queued-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work)
        # Without a Maildir root the backend uses a distinct Notmuch raw read command.
        settings = profile.read_text(encoding="utf-8").splitlines(keepends=True)
        profile.write_text(
            "".join(line for line in settings if not line.startswith("mail_root = ")),
            encoding="utf-8",
        )
        launch_env, log = watch_notmuch(work, env, hold_tag='id:"first@example.test"')
        smoke(
            binary, work, profile, launch_env,
            lambda terminal: exercise_queued_raw(terminal, work, args, env, log),
            writable=True,
        )

    for name in ("raw", "browser-pager", "browser-index"):
        with tempfile.TemporaryDirectory(prefix=f"carta-smoke-{name}-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work)
            configure_browser(work, profile)
            launch_env = wrap_notmuch(work, env)

            def scenario(terminal):
                if name == "raw":
                    exercise_raw(terminal, work, args)
                else:
                    exercise_browser(terminal, work, args, from_index=name == "browser-index")

            smoke(binary, work, profile, launch_env, scenario, writable=False)
    print("Carta raw message and browser PTY smoke test passed")


if __name__ == "__main__":
    main()
