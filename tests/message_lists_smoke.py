#!/usr/bin/env python3
"""Exercise attachment and link lists while their Notmuch queries are stalled."""

import argparse
from functools import partial
from pathlib import Path
import tempfile
import time

from reader_preview_smoke import (
    FIRST_QUERY,
    INDEX,
    SECOND_QUERY,
    expect_body_cancelled,
    quit_index,
    wait_for_held_body,
)
from terminal_smoke import (
    ATTACHMENT_NAME,
    DECOY_BODY,
    DECOY_SUBJECT,
    ENTER_SCREEN,
    FIRST_BODY,
    FIXTURE_URL,
    SECOND_BODY,
    THREAD_SUBJECT,
    create_fixture,
    notmuch_calls,
    open_thread,
    return_to_index,
    smoke,
    wait_notmuch_call,
    watch_for_late_results,
    watch_notmuch,
)


SECOND_URL = "https://example.test/carta/second-message"
PAGER = "Carta · Message"
ATTACHMENTS = "Carta · Attachments"
LINKS = "Carta · Links"
LOADING_ATTACHMENTS = "Loading attachments… · Esc cancels"
LOADING_LINKS = "Loading links… · Esc cancels"


def begin_list(terminal, work, log, key, query, footer):
    (work / "arm-body").touch()
    start = len(terminal.output)
    before = len(notmuch_calls(log))
    terminal.send(key)
    terminal.expect(footer, after=start, timeout=3)
    wait_notmuch_call(log, "show", query, before)
    return start, wait_for_held_body(work)


def release_abandoned_list(terminal, work, start, title):
    (work / "release-body").touch()
    watch_for_late_results(terminal, time.monotonic() + 0.5)
    if title.encode() in terminal.output[start:]:
        raise AssertionError(f"{title} painted after its request was abandoned")


def exercise_pager_attachments(terminal, work, open_key, log, *, cancel):
    terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT, THREAD_SUBJECT)
    terminal.send("j")
    open_thread(terminal, open_key)
    opening, pid = begin_list(terminal, work, log, "v", FIRST_QUERY, LOADING_ATTACHMENTS)

    before = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(PAGER, "Message 1/2", FIRST_BODY, LOADING_ATTACHMENTS, after=start, timeout=3)
    if any("--part=0" in call for call in notmuch_calls(log)[before:]):
        raise AssertionError("Resizing triggered another message lookup")

    if cancel == "n":
        start = len(terminal.output)
        terminal.send(cancel)
        terminal.expect("Message 2/2", SECOND_BODY, after=start, timeout=3)
        expect_body_cancelled(pid)
    else:
        start = len(terminal.output)
        terminal.send(cancel)
        terminal.expect("Attachment list cancelled", after=start, timeout=3)
        expect_body_cancelled(pid)
        start = len(terminal.output)
        terminal.resize(109, 27)
        terminal.expect(PAGER, "Message 1/2", FIRST_BODY, after=start, timeout=3)

    release_abandoned_list(terminal, work, opening, ATTACHMENTS)
    if cancel == "n":
        start = len(terminal.output)
        terminal.send("p")
        terminal.expect("Message 1/2", FIRST_BODY, after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("v")
    terminal.expect(ATTACHMENTS, f"{ATTACHMENT_NAME} · application/octet-stream", after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(PAGER, "Message 1/2", FIRST_BODY, after=start)
    return_to_index(terminal)
    quit_index(terminal)


def exercise_attachments_after_read_mark(terminal, work, open_key, log):
    terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT, THREAD_SUBJECT)
    terminal.send("j")
    open_thread(terminal, open_key)
    terminal.expect("Marking read…", timeout=3)
    wait_notmuch_call(log, "tag", FIRST_QUERY, 0)

    start = len(terminal.output)
    terminal.send("v")
    terminal.expect("Waiting for Notmuch to finish marking read…", after=start, timeout=3)
    start = len(terminal.output)
    (work / "release-tag").touch()
    terminal.expect(ATTACHMENTS, f"{ATTACHMENT_NAME} · application/octet-stream", after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(PAGER, "Message 1/2", FIRST_BODY, after=start)
    return_to_index(terminal)
    quit_index(terminal)


def exercise_index_links(terminal, work, open_key, log, *, links_key):
    terminal.expect(ENTER_SCREEN, INDEX, DECOY_SUBJECT, THREAD_SUBJECT)
    terminal.send("j")
    opening, pid = begin_list(terminal, work, log, links_key, SECOND_QUERY, LOADING_LINKS)

    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(INDEX, DECOY_SUBJECT, THREAD_SUBJECT, LOADING_LINKS, after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("k" + open_key)
    terminal.expect(PAGER, f"Subject: {DECOY_SUBJECT}", DECOY_BODY, after=start, timeout=3)
    expect_body_cancelled(pid)
    release_abandoned_list(terminal, work, opening, LINKS)
    return_to_index(terminal)

    start = len(terminal.output)
    terminal.send("j" + links_key)
    terminal.expect(LINKS, SECOND_URL, after=start)
    if FIXTURE_URL.encode() in terminal.output[start:]:
        raise AssertionError("The Index link list included the first message's URL")
    return_to_index(terminal)

    start = len(terminal.output)
    terminal.send("/")
    terminal.expect("Limit (Notmuch query)", after=start)
    start = len(terminal.output)
    terminal.send(FIRST_QUERY + "\r")
    terminal.expect("Carta · Inbox · 1 threads", THREAD_SUBJECT, after=start)
    start = len(terminal.output)
    terminal.send(links_key)
    terminal.expect(LINKS, FIXTURE_URL, after=start)
    if SECOND_URL.encode() in terminal.output[start:]:
        raise AssertionError("The limited Index link list included the excluded message's URL")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Inbox · 1 threads", after=start)
    quit_index(terminal)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    parser.add_argument("--links-key", default="L", help="generated key binding for List links")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    scenarios = [
        ("attachments-escape", FIRST_QUERY, partial(exercise_pager_attachments, cancel="\x1b")),
        ("attachments-next", FIRST_QUERY, partial(exercise_pager_attachments, cancel="n")),
        ("attachments-after-read-mark", None, exercise_attachments_after_read_mark),
        ("index-links", SECOND_QUERY, partial(exercise_index_links, links_key=args.links_key)),
    ]
    for name, held_list_query, scenario in scenarios:
        with tempfile.TemporaryDirectory(prefix=f"carta-smoke-lists-{name}-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, second_body=f"{SECOND_BODY}\n\n{SECOND_URL}")
            writable = held_list_query is None
            if writable:
                launch_env, log = watch_notmuch(work, env, hold_tag=FIRST_QUERY)
            else:
                launch_env, log = watch_notmuch(
                    work, env, hold_body=held_list_query, arm_body=work / "arm-body",
                )
            smoke(
                binary, work, profile, launch_env,
                lambda terminal: scenario(terminal, work, args.open_key, log),
                writable=writable,
            )
    print("Carta message lists PTY smoke test passed")


if __name__ == "__main__":
    main()
