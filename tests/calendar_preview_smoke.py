#!/usr/bin/env python3
"""Exercise native iCalendar attachment previews in a PTY."""

import argparse
from email import policy
from email.message import EmailMessage
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

from terminal_smoke import ENTER_SCREEN, LEAVE_SCREEN, create_fixture, smoke, watch_for_late_results


INDEX = "Carta · Inbox · 3 threads"
ATTACHMENTS = "Carta · Attachments"
PREVIEW = "Carta · Calendar invitation"
SUBJECT = "Fixture calendar invitation"
BODY = "Three fixture calendar attachments."
TIMED_NAME = "part-3.ics"
ALL_DAY_NAME = "retreat.ics"
INVALID_NAME = "broken.ics"
TIMED_SUMMARY = "Quarterly planning, review"
ALL_DAY_SUMMARY = "Offsite retreat"


def event(uid, *properties):
    lines = (
        "BEGIN:VCALENDAR",
        "VERSION:2.0",
        "PRODID:-//Carta//PTY fixture//EN",
        "BEGIN:VEVENT",
        f"UID:{uid}",
        "DTSTAMP:20261204T000000Z",
        *properties,
        "END:VEVENT",
        "END:VCALENDAR",
        "",
    )
    return "\r\n".join(lines).encode("utf-8")


TIMED = event(
    "planning@example.test",
    r"SUMMARY:Quarterly planning\, review",
    "DTSTART;TZID=America/New_York:20261204T100000",
    "DTEND:20261204T160000Z",
    "ORGANIZER;CN=Fixture Organizer:mailto:organizer@example.test",
    "LOCATION:Meeting room B",
    r"DESCRIPTION:Review the quarterly plan.\nBring your notes.",
)
ALL_DAY = event(
    "retreat@example.test",
    f"SUMMARY:{ALL_DAY_SUMMARY}",
    "DTSTART;VALUE=DATE:20261205",
    "DTEND;VALUE=DATE:20261206",
)


def create_calendar_fixture(work, *, gated):
    profile, env = create_fixture(work)
    message = EmailMessage(policy=policy.SMTP)
    message["Message-ID"] = "<calendar@example.test>"
    message["From"] = "Fixture Sender <fixture@example.test>"
    message["To"] = "one@example.test"
    message["Subject"] = SUBJECT
    message["Date"] = "4 Jan 2025 12:00:00 +0000"
    message.set_content(BODY)
    message.add_attachment(TIMED, maintype="text", subtype="calendar", disposition="inline")
    for name, payload in (
        (ALL_DAY_NAME, ALL_DAY),
        (INVALID_NAME, b"BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:Broken\r\n"),
    ):
        message.add_attachment(payload, maintype="text", subtype="calendar", filename=name)
    (work / "mail" / "one" / "Inbox" / "new" / "calendar").write_bytes(message.as_bytes())
    subprocess.run(
        ["notmuch", "new", "--no-hooks"], cwd=work, env=env, check=True, capture_output=True,
        timeout=10,
    )

    bin_dir = work / "bin"
    bin_dir.mkdir()
    viewer = bin_dir / ("open" if sys.platform == "darwin" else "xdg-open")
    viewer.write_text(
        f"""#!{sys.executable}
from pathlib import Path
import sys

Path("viewer-output").write_bytes(Path(sys.argv[1]).read_bytes())
""",
        encoding="utf-8",
    )
    viewer.chmod(0o700)
    if gated:
        gate_notmuch(bin_dir, env)
    return profile, dict(env, PATH=f"{bin_dir}{os.pathsep}{env['PATH']}")


def gate_notmuch(bin_dir, env):
    real_notmuch = shutil.which("notmuch", path=env["PATH"])
    wrapper = bin_dir / "notmuch"
    wrapper.write_text(
        f"""#!{sys.executable}
import os
from pathlib import Path
import sys
import time

args = sys.argv[1:]
if "show" in args and "--format=raw" in args and any(a.startswith("--part=") for a in args):
    waiting = Path("calendar-part-waiting")
    if not waiting.exists():
        waiting.touch()
        deadline = time.monotonic() + 10
        while not Path("release-calendar-part").exists():
            if time.monotonic() >= deadline:
                raise SystemExit("calendar fixture did not receive release marker")
            time.sleep(0.02)
os.execv({real_notmuch!r}, [{real_notmuch!r}, *args])
""",
        encoding="utf-8",
    )
    wrapper.chmod(0o700)


def open_attachments(terminal, open_key):
    terminal.expect(ENTER_SCREEN, INDEX, SUBJECT)
    start = len(terminal.output)
    terminal.send(open_key)
    terminal.expect("Carta · Message", SUBJECT, BODY, after=start)
    start = len(terminal.output)
    terminal.send("v")
    terminal.expect(ATTACHMENTS, TIMED_NAME, ALL_DAY_NAME, INVALID_NAME, after=start)


def quit_attachments(terminal):
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Message", BODY, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(INDEX, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_preview(terminal, open_key, work):
    open_attachments(terminal, open_key)
    start = len(terminal.output)
    terminal.send("\r")
    terminal.expect(
        PREVIEW,
        TIMED_SUMMARY,
        "2026-12-04 10:00:00 America/New_York",
        "2026-12-04 16:00:00 UTC",
        "Fixture Organizer",
        "organizer@example.test",
        "Meeting room B",
        "Review the quarterly plan.",
        "Bring your notes.",
        after=start,
    )
    if LEAVE_SCREEN in terminal.output[start:] or (work / "viewer-output").exists():
        raise AssertionError("The native preview invoked the system attachment viewer")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(ATTACHMENTS, after=start)
    start = len(terminal.output)
    terminal.send("s")
    terminal.expect(f"Save attachment to path: {TIMED_NAME}", after=start)
    start = len(terminal.output)
    terminal.send("\x7f" * len(TIMED_NAME) + "saved.ics\r")
    terminal.expect("Saved saved.ics", after=start)
    if (work / "saved.ics").read_bytes() != TIMED:
        raise AssertionError("Saving an invitation changed its original MIME bytes")

    start = len(terminal.output)
    terminal.send("O")
    terminal.expect(LEAVE_SCREEN, ENTER_SCREEN, after=start)
    entered = terminal.output.index(ENTER_SCREEN, start)
    terminal.expect(ATTACHMENTS, after=entered)
    if (work / "viewer-output").read_bytes() != TIMED:
        raise AssertionError("The explicit system viewer did not receive the original invitation")

    start = len(terminal.output)
    terminal.send("j\r")
    terminal.expect(
        PREVIEW,
        ALL_DAY_SUMMARY,
        "Starts: 2026-12-05 (all-day)",
        "Ends: 2026-12-06 (all-day, exclusive)",
        after=start,
    )
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(ATTACHMENTS, after=start)
    start = len(terminal.output)
    terminal.send("j\r")
    terminal.expect("Could not preview calendar invitation", after=start)
    start = len(terminal.output)
    terminal.resize(112, 27)
    terminal.expect(ATTACHMENTS, INVALID_NAME, after=start)
    quit_attachments(terminal)


def wait_for_extraction(work):
    deadline = time.monotonic() + 3
    while not (work / "calendar-part-waiting").exists():
        if time.monotonic() >= deadline:
            raise AssertionError("Notmuch did not pause during attachment extraction")
        time.sleep(0.02)


def exercise_cancel(terminal, open_key, work):
    open_attachments(terminal, open_key)
    started = len(terminal.output)
    terminal.send("\r")
    try:
        terminal.expect("Loading calendar invitation…", after=started, timeout=3)
        wait_for_extraction(work)
        start = len(terminal.output)
        terminal.resize(112, 27)
        terminal.expect(ATTACHMENTS, TIMED_NAME, "Loading calendar invitation…", after=start, timeout=3)

        start = len(terminal.output)
        terminal.send("\x1b")
        terminal.expect("Calendar preview cancelled", after=start, timeout=3)

        replacement = len(terminal.output)
        terminal.send("j\r")
        terminal.expect("Loading calendar invitation…", after=replacement, timeout=3)
    finally:
        (work / "release-calendar-part").touch()

    terminal.expect(PREVIEW, ALL_DAY_SUMMARY, after=replacement)
    if TIMED_SUMMARY.encode() in terminal.output[started:]:
        raise AssertionError("The cancelled calendar preview appeared during its replacement")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(ATTACHMENTS, after=start)
    quit_attachments(terminal)


def exercise_viewer_cancellation(terminal, open_key, work):
    open_attachments(terminal, open_key)
    viewer_output = work / "viewer-output"
    started = len(terminal.output)
    terminal.send("O")
    try:
        terminal.expect("Opening attachment…", "Esc cancels", after=started, timeout=3)
        wait_for_extraction(work)
        start = len(terminal.output)
        terminal.resize(115, 28)
        terminal.expect(ATTACHMENTS, TIMED_NAME, "Opening attachment…", after=start, timeout=3)
        start = len(terminal.output)
        terminal.send("\x1b")
        terminal.expect("Attachment open cancelled", after=start, timeout=3)
    finally:
        (work / "release-calendar-part").touch()

    watch_for_late_results(terminal, time.monotonic() + 0.5)
    if LEAVE_SCREEN in terminal.output[started:] or viewer_output.exists():
        raise AssertionError("The cancelled attachment extraction launched the viewer")

    start = len(terminal.output)
    terminal.send("O")
    terminal.expect(LEAVE_SCREEN, after=start)
    handoff = terminal.output.index(LEAVE_SCREEN, start) + len(LEAVE_SCREEN)
    terminal.expect(ENTER_SCREEN, ATTACHMENTS, after=handoff)
    if viewer_output.read_bytes() != TIMED:
        raise AssertionError("The viewer received different bytes from the original MIME payload")
    quit_attachments(terminal)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    for gated, scenario in (
        (False, exercise_preview),
        (True, exercise_cancel),
        (True, exercise_viewer_cancellation),
    ):
        with tempfile.TemporaryDirectory(prefix="carta-smoke-calendar-") as directory:
            work = Path(directory)
            profile, env = create_calendar_fixture(work, gated=gated)
            smoke(
                binary, work, profile, env,
                lambda terminal: scenario(terminal, args.open_key, work),
                writable=False,
            )
    print("Carta calendar preview PTY smoke test passed")


if __name__ == "__main__":
    main()
