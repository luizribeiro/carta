#!/usr/bin/env python3
"""Exercise deep scrolling in the decoded and raw Pager with a synthetic message."""

import argparse
from pathlib import Path
import tempfile

from terminal_smoke import (
    DECOY_BODY,
    DECOY_SUBJECT,
    ENTER_SCREEN,
    LEAVE_SCREEN,
    THREAD_SUBJECT,
    create_fixture,
    return_to_index,
    smoke,
)


TOP = "Long Pager start"
TAIL = "Long Pager tail"
RAW_TOP = "Message-ID: <first@example.test>"
HOME = "\x1b[H"
INTERACTION_TIMEOUT = 2
WRAP_TIMEOUT = 15


def install_long_message(work):
    source = work / "mail" / "one" / "Inbox" / "new" / "first"
    # Preserve the envelope already indexed by create_fixture.
    headers = source.read_bytes().split(b"\nContent-Type:", 1)[0]
    with source.open("wb") as message:
        message.write(headers + b"\nContent-Type: text/plain; charset=us-ascii\n\n")
        message.write(f"{TOP}\n".encode())
        for index in range(1, 33):
            message.write(f"Long Pager row {index:02d}\n".encode())
        message.write(b"x" * (24 * 1024 * 1024))
        message.write(f"\n{TAIL}\n".encode())


def exercise_pager(terminal, open_key, raw_key, end_key):
    def press(keys, *visible, timeout=INTERACTION_TIMEOUT):
        start = len(terminal.output)
        terminal.send(keys)
        terminal.expect(*visible, after=start, timeout=timeout)

    def resize(width, height, *visible):
        start = len(terminal.output)
        terminal.resize(width, height)
        terminal.expect(*visible, after=start, timeout=WRAP_TIMEOUT)

    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads", DECOY_SUBJECT, THREAD_SUBJECT)
    resize(100, 37, DECOY_SUBJECT, THREAD_SUBJECT)
    press("j" + open_key, f"Subject: {THREAD_SUBJECT}", TOP, timeout=WRAP_TIMEOUT)
    press(end_key + "k", f"Subject: {DECOY_SUBJECT}", DECOY_BODY)
    press("j", f"Subject: {THREAD_SUBJECT}", TOP, timeout=WRAP_TIMEOUT)

    for top in (TOP, RAW_TOP):
        if top == RAW_TOP:
            press(raw_key, RAW_TOP, timeout=WRAP_TIMEOUT)
        press("\x04" * 2, "Long Pager row 13")
        press(end_key + HOME, top)
        press(end_key, "Wrapping body…")
        resize(86, 41, TAIL)
        press(HOME, top)
        resize(100, 37, TOP)

    return_to_index(terminal)
    press("q", LEAVE_SCREEN)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    parser.add_argument("--raw-key", default="`", help="generated key binding for Raw message")
    parser.add_argument("--end-key", default="G", help="generated key binding for Last")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-long-pager-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work)
        install_long_message(work)
        smoke(binary, work, profile, env,
              lambda terminal: exercise_pager(terminal, args.open_key, args.raw_key, args.end_key),
              writable=False)
    print("Carta long Pager PTY smoke test passed")


if __name__ == "__main__":
    main()
