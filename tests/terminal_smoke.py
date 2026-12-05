#!/usr/bin/env python3
"""Smoke-test a built Carta binary with isolated Notmuch mail and a PTY."""

import argparse
import base64
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pty
import re
import select
import shlex
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import termios
import time
from datetime import datetime, timedelta, timezone
from email import policy
from email.message import EmailMessage
from email.parser import BytesParser, Parser
from email.utils import format_datetime


THREAD_SUBJECT = "Carta fixture conversation"
FIRST_BODY = "First account fixture body"
FIXTURE_URL = "https://example.test/carta/fixture?mode=links"
PROJECT_SUBJECT = "Unconfigured Projects fixture thread"
RESEARCH_SUBJECT = "Research fixture thread created during the session"
SYNC_SUBJECT = "Message delivered by the synthetic sync command"
SYNC_FAILURE = "Fixture IMAP authentication failed"
REINDEX_FAILURE = "Fixture Notmuch database write failed"
MOVE_HOOK_OUTPUT = "Fixture automatic move rules output"
MOVE_HOOK_SUBJECT = "Message deposited by the fixture move hook"
REFRESH_SUBJECT = "Message found by timed read-only refresh"
SECOND_BODY = "Second account fixture body"
DUPLICATE_BODY = "First account copy of second message"
DECOY_SUBJECT = "Newer fixture thread"
DECOY_BODY = "Separate fixture body"
ATTACHMENT_NAME = "sample.bin"
OUTBOUND_ATTACHMENT_NAME = "outbound fixture.bin"
ATTACHMENT_BYTES = b"Carta\x00fixture\xff\r\n" + bytes(range(256))
COMPOSE_SUBJECT = "Fixture edited subject"
COMPOSE_BODY = "Fixture body edited outside Carta"
ACCOUNT_DISPLAY_NAME = 'Élise, "Ops" \\ Desk'
PRIVATE_ADDRESS = "private@example.test"
DRAFT_SUBJECT = "Persisted fixture draft"
DRAFT_BODY = "Original editable text from the Drafts Maildir"
DRAFT_HEADER = "X-Carta-Draft-Fixture: persisted"
NEOMUTT_SUBJECT = "Re: Carta fixture conversation"
NEOMUTT_BODY = "Café fixture with a split word and a decoded body."
NEOMUTT_BOUNDARY = "neomutt-fixture-boundary"
NEOMUTT_POSTPONE = "First editor edit, before postponing."
NEOMUTT_SEND = "Second editor edit, before sending."
NEOMUTT_TEXT_NAME = "latin-notes.txt"
NEOMUTT_TEXT_BYTES = b"caf\xe9 = fixture\r\n"
NEOMUTT_BIN_NAME = "fixture-packet.bin"
NEOMUTT_PARENT = "<second@example.test>"
NEOMUTT_REFERENCES = "<first@example.test> <second@example.test>"
EDITOR_MARKER = "Fixture editor finished"
ENTER_SCREEN = b"\x1b[?1049h"
LEAVE_SCREEN = b"\x1b[?1049l"
REDRAW_SCREEN = b"\x1b[1;1H\x1b[2J"


def write_message(
    maildir, identifier, address, subject, day, body, parent=None, attachment=False, *, date=None,
):
    message = EmailMessage()
    message["Message-ID"] = f"<{identifier}@example.test>"
    message["From"] = "Fixture Sender <fixture@example.test>"
    message["To"] = address
    message["Subject"] = subject
    message["Date"] = date or f"{day} Jan 2025 12:00:00 +0000"
    if parent:
        message["In-Reply-To"] = f"<{parent}@example.test>"
        message["References"] = message["In-Reply-To"]
    message.set_content(body)
    if attachment:
        message.add_attachment(
            ATTACHMENT_BYTES, maintype="application", subtype="octet-stream",
            filename=ATTACHMENT_NAME,
        )
    (maildir / "new" / identifier).write_bytes(message.as_bytes())


def create_maildir(folder):
    for subdir in ("cur", "new", "tmp"):
        (folder / subdir).mkdir(parents=True)


def create_fixture(
    work, *, compose=False, archive=False, duplicate=False, projects=False, drafts=False,
    outbound=False, sync=False, trash=False, reader=False, send_mode=None, move_mode=None,
    account_display_names=None, second_body=SECOND_BODY,
):
    mail = work / "mail"
    accounts = {"one": "one@example.test", "two": "two@example.test"}
    notmuch_config = work / "notmuch.ini"
    notmuch_config.write_text(
        f"[database]\npath={mail}\n"
        "[user]\nname=Fixture User\nprimary_email=one@example.test\n"
        "other_email=two@example.test;\n"
        "[new]\ntags=unread;inbox;\n"
        "[maildir]\nsynchronize_flags=true\n",
        encoding="utf-8",
    )
    profile = work / "carta.toml"
    commands = (
        create_compose_commands(work, persisted=drafts, outbound=outbound, send_mode=send_mode)
        if compose or drafts else {}
    )
    settings = []
    if compose or drafts:
        editor = shlex.join(commands["editor"])
        settings.append(f"editor = {json.dumps(editor)}")
    if compose and not archive:
        settings.append(f"move_command = {json.dumps(commands['move'])}")
    if archive:
        move = json.dumps(create_archive_hook(work, duplicate=duplicate, mode=move_mode))
        settings.append(f"move_command = {move}")
    if sync:
        command = json.dumps(create_sync_hook(work, notmuch_config, sync))
        settings.append(f"sync_command = {command}")
    account_tables = []
    for name, address in accounts.items():
        folder = f"{name}/Inbox"
        create_maildir(mail / folder)
        account = (
            f'[[accounts]]\nname = "{name}"\naddress = "{address}"\n'
            f'inbox = "{folder}"\n'
        )
        if account_display_names and name in account_display_names:
            display_name = json.dumps(account_display_names[name], ensure_ascii=False)
            account += f"display_name = {display_name}\n"
        if compose:
            send = json.dumps([*commands["send"], name])
            account += f'send_command = {send}\nsent = "{name}/Sent"\n'
            account += f"copy_sent = {str(name == 'one').lower()}\n"
        else:
            account += 'send_command = ["false"]\n'
        if archive:
            account += f'archive = "{name}/Archive"\n'
        if trash and name == "two":
            account += 'trash = "two/Trash"\n'
        if (drafts or outbound) and name == "one":
            account += 'drafts = "one/Drafts"\n'
        account_tables.append(account)
    profile.write_text(
        f"notmuch_config = {json.dumps(str(notmuch_config))}\n"
        f"mail_root = {json.dumps(str(mail))}\n"
        + "\n".join([*settings, "", *account_tables]),
        encoding="utf-8",
    )

    one, two = (mail / name / "Inbox" for name in accounts)
    first_body = FIRST_BODY
    if reader:
        first_body += "\n" + "\n".join(f"Reader body row {row:02}" for row in range(1, 45))
    write_message(
        one, "first", accounts["one"], THREAD_SUBJECT, 1,
        f"{first_body}\n\nMore information: {FIXTURE_URL}",
        attachment=True,
    )
    write_message(
        two, "second", accounts["two"], f"Re: {THREAD_SUBJECT}", 2,
        second_body, parent="first",
    )
    write_message(one, "decoy", accounts["one"], DECOY_SUBJECT, 3, DECOY_BODY)
    if duplicate:
        write_message(
            one, "second", accounts["one"], f"Re: {THREAD_SUBJECT}", 2,
            DUPLICATE_BODY, parent="first",
        )

    if projects:
        folder = mail / "Projects"
        create_maildir(folder)
        write_message(
            folder, "project", accounts["one"], PROJECT_SUBJECT, 4,
            "Independent unconfigured folder content.",
        )

    if drafts or outbound:
        draft = work / "mail" / "one" / "Drafts"
        create_maildir(draft)
    if drafts:
        (draft / "cur" / "persisted:2,DS").write_text(
            "From: one@example.test\n"
            "To: fixture-recipient@example.test\n"
            "Date: 6 Jan 2025 12:00:00 +0000\n"
            "Message-ID: <persisted@example.test>\n"
            f"Subject: {DRAFT_SUBJECT}\n{DRAFT_HEADER}\n\n{DRAFT_BODY}\n",
            encoding="utf-8",
        )

    env = os.environ.copy()
    for name in ("NOTMUCH_DATABASE", "NOTMUCH_PROFILE"):
        env.pop(name, None)
    temp = work / "tmp"
    temp.mkdir()
    env.update(
        TMPDIR=str(temp),
        NOTMUCH_CONFIG=str(notmuch_config),
        TERM="xterm-256color",
        XDG_CONFIG_HOME=str(work / "config"),
        XDG_DATA_HOME=str(work / "data"),
        XDG_STATE_HOME=str(work / "state"),
    )
    subprocess.run(
        ["notmuch", "new", "--no-hooks"],
        cwd=work,
        env=env,
        check=True,
        capture_output=True,
        timeout=10,
    )
    return profile, env


def create_neomutt_fixture(work):
    profile, env = create_fixture(work, compose=True, outbound=True)
    source = work / "mail" / "one" / "Drafts" / "cur" / "neomutt-draft:2,DS"
    binary = base64.encodebytes(ATTACHMENT_BYTES).decode("ascii").splitlines()
    raw = [
        "From: one@example.test",
        "To: fixture-recipient@example.test",
        f"Bcc: {PRIVATE_ADDRESS}",
        "Message-ID: <neomutt-draft@example.test>",
        f"In-Reply-To: {NEOMUTT_PARENT}",
        f"References: {NEOMUTT_REFERENCES}",
        f"Subject: {NEOMUTT_SUBJECT}",
        "Date: Mon, 6 Jan 2025 12:00:00 +0000",
        "Mutt-Fcc: =Sent",
        "X-Mutt-Fcc: =Sent",
        "MIME-Version: 1.0",
        f'Content-Type: multipart/mixed; boundary="{NEOMUTT_BOUNDARY}"',
        "",
        f"--{NEOMUTT_BOUNDARY}",
        "Content-Type: text/plain; charset=utf-8; format=flowed; delsp=yes",
        "Content-Transfer-Encoding: quoted-printable",
        "",
        "Caf=C3=A9 fixture with a split wor=20",
        "d and a decoded body.",
        f"--{NEOMUTT_BOUNDARY}",
        f'Content-Type: text/plain; charset=iso-8859-1; name="{NEOMUTT_TEXT_NAME}"',
        f'Content-Disposition: attachment; filename="{NEOMUTT_TEXT_NAME}"',
        "Content-Transfer-Encoding: quoted-printable",
        "",
        "caf=E9 =3D fixture=0D=0A",
        f"--{NEOMUTT_BOUNDARY}",
        f'Content-Type: application/octet-stream; name="{NEOMUTT_BIN_NAME}"',
        f'Content-Disposition: attachment; filename="{NEOMUTT_BIN_NAME}"',
        "Content-Transfer-Encoding: base64",
        "",
        *binary,
        f"--{NEOMUTT_BOUNDARY}--",
        "",
    ]
    source.write_bytes("\r\n".join(raw).encode("ascii"))
    (work / "editor.py").write_text(
        f"""import os
from pathlib import Path
import sys
import termios
from email import policy
from email.parser import Parser

assert all(os.isatty(fd) for fd in (0, 1, 2))
flags = termios.tcgetattr(0)[3]
assert flags & termios.ICANON and flags & termios.ECHO
draft = Path(sys.argv[1])
original = draft.read_text(encoding="utf-8")
parsed = Parser(policy=policy.default).parsestr(original)
assert not parsed.is_multipart() and {NEOMUTT_BOUNDARY!r} not in original
assert "Content-Transfer-Encoding:" not in original
assert {NEOMUTT_BODY!r} in parsed.get_payload()
assert str(parsed["In-Reply-To"]) == {NEOMUTT_PARENT!r}
assert str(parsed["References"]) == {NEOMUTT_REFERENCES!r}
assert str(parsed["Bcc"]) == {PRIVATE_ADDRESS!r}
calls = Path("editor-calls")
if calls.exists():
    assert {NEOMUTT_POSTPONE!r} in parsed.get_payload()
    edit = {NEOMUTT_SEND!r}
else:
    edit = {NEOMUTT_POSTPONE!r}
draft.write_text(original.rstrip() + "\\n\\n" + edit + "\\n", encoding="utf-8")
with calls.open("a", encoding="utf-8") as log:
    log.write("edited\\n")
print({EDITOR_MARKER!r}, flush=True)
""",
        encoding="utf-8",
    )
    subprocess.run(
        ["notmuch", "new", "--no-hooks"],
        cwd=work, env=env, check=True, capture_output=True, timeout=10,
    )
    return profile, env, source


def create_stream_fixture(work):
    profile, env = create_fixture(work)
    mailbox = work / "mail" / "two" / "Inbox"
    midnight = datetime(2025, 2, 1, tzinfo=timezone.utc)
    for row in range(1, 106):
        write_message(
            mailbox, f"stream-{row:03}", "two@example.test",
            f"Stream thread {row:03}", 1, f"Stream fixture body {row:03}",
            date=format_datetime(midnight + timedelta(minutes=row)),
        )
    subprocess.run(
        ["notmuch", "new", "--no-hooks"],
        cwd=work, env=env, check=True, capture_output=True, timeout=10,
    )
    return profile, env


def create_compose_commands(work, *, persisted=False, outbound=False, send_mode=None):
    editor = work / "editor.py"
    message = (
        "From: one@example.test\n"
        "To: fixture-recipient@example.test\n"
        f"Bcc: {PRIVATE_ADDRESS}\nSubject: {COMPOSE_SUBJECT}\n\n{COMPOSE_BODY}\n"
    )
    expected = (DRAFT_HEADER, DRAFT_BODY) if persisted else ("From: one@example.test",)
    editor.write_text(
        f"""import os
from pathlib import Path
import sys
import termios
from email import policy
from email.parser import Parser

assert all(os.isatty(fd) for fd in (0, 1, 2))
flags = termios.tcgetattr(0)[3]
assert flags & termios.ICANON and flags & termios.ECHO
draft = Path(sys.argv[1])
original = draft.read_text()
assert all(fragment in original for fragment in {expected!r})
if {outbound!r}:
    calls = Path("editor-calls")
    if calls.exists():
        parsed = Parser(policy=policy.default).parsestr(original)
        assert not parsed.is_multipart()
        assert {COMPOSE_BODY!r} in original
    with calls.open("a") as log:
        log.write("edited\\n")
draft.write_text({message!r})
print({EDITOR_MARKER!r}, flush=True)
""",
        encoding="utf-8",
    )
    send = work / "send.py"
    send.write_text(
        f"""from pathlib import Path
import sys
import time

with Path("send-calls").open("a") as calls:
    calls.write(sys.argv[1] + "\\n")
Path("submitted.eml").write_bytes(sys.stdin.buffer.read())
mode = {send_mode!r}
if mode is not None:
    Path("sender-waiting").touch()
    deadline = time.monotonic() + 15
    while not Path("release-send").exists():
        if time.monotonic() >= deadline:
            raise SystemExit("fake sender did not receive release marker")
        time.sleep(0.02)
    if mode == "fail":
        raise SystemExit(27)
""",
        encoding="utf-8",
    )
    move = work / "move.py"
    move.write_text(
        'from pathlib import Path\nPath("move-called").touch()\n', encoding="utf-8"
    )
    return {
        "editor": [sys.executable, str(editor)],
        "send": [sys.executable, str(send)],
        "move": [sys.executable, str(move)],
    }


def create_archive_hook(work, *, duplicate=False, mode=None):
    if mode == "fail":
        incoming = work / "move-fixture"
        create_maildir(incoming)
        write_message(
            incoming, "filed-by-hook", "one@example.test", MOVE_HOOK_SUBJECT, 7,
            "The fixture hook moved this message before it failed.",
        )
    hook = work / "verify-archive.py"
    hook.write_text(
        """import json
from pathlib import Path
import shutil
import subprocess
import sys
import time

root = Path.cwd() / "mail"
def search(id):
    result = subprocess.run(
        ["notmuch", "search", "--output=files", "--format=json", f"id:{id}@example.test"],
        check=True, capture_output=True, timeout=5,
    )
    return [Path(path) for path in json.loads(result.stdout)]

first = search("first")
second = search("second")
originals = list((root / "two" / "Inbox").glob("*/second*"))
archived = [path for path in second if path.parent.parent == root / "two" / "Archive"]
expected = {root / "two" / "Archive"}
if sys.argv[1] == "duplicate":
    expected.add(root / "one" / "Inbox")
seen = {
    "first": [str(path.relative_to(root)) for path in first],
    "second": [str(path.relative_to(root)) for path in second],
    "originals": [str(path.relative_to(root)) for path in originals],
    "archive_exists": len(archived) == 1 and archived[0].is_file(),
}
report = Path("archive-hook.json")
with report.open("x") as record:
    json.dump(seen, record)
assert len(first) == 1 and first[0].parent.parent == root / "one" / "Inbox"
assert len(second) == len(expected)
assert {path.parent.parent for path in second} == expected
assert not originals and seen["archive_exists"]
print(sys.argv[3], flush=True)
if sys.argv[2] == "gated":
    Path("archive-waiting").touch()
    deadline = time.monotonic() + 15
    while not Path("release-archive").exists():
        if time.monotonic() >= deadline:
            raise SystemExit("archive fixture did not receive release marker")
        time.sleep(0.02)
if sys.argv[2] == "fail":
    shutil.copyfile(
        Path("move-fixture") / "new" / "filed-by-hook",
        root / "one" / "Inbox" / "new" / "filed-by-hook",
    )
    raise SystemExit(23)
""",
        encoding="utf-8",
    )
    return [sys.executable, str(hook), "duplicate" if duplicate else "single", mode or "", MOVE_HOOK_OUTPUT]


def create_sync_hook(work, notmuch_config, mode):
    incoming = work / "remote-fixture"
    create_maildir(incoming)
    write_message(
        incoming, "synced", "one@example.test", SYNC_SUBJECT, 7,
        "This fixture message was delivered only by the configured fake sync.",
    )
    hook = work / "fixture-sync.py"
    hook.write_text(
        f"""import os
from pathlib import Path
import shutil
import sys
import time

actual_config = os.environ.get("NOTMUCH_CONFIG")
with Path("sync-calls").open("a") as calls:
    calls.write(repr(actual_config) + "\\n")
assert actual_config == sys.argv[1]
time.sleep(0.2)
if {mode!r} == "hook-failure":
    print({SYNC_FAILURE!r}, file=sys.stderr, flush=True)
    raise SystemExit(23)
source = Path("remote-fixture") / "new" / "synced"
target = Path("mail") / "one" / "Inbox" / "new" / "synced"
with source.open("rb") as incoming, target.open("xb") as received:
    shutil.copyfileobj(incoming, received)
if {mode!r} == "gated":
    Path("sync-waiting").touch()
    deadline = time.monotonic() + 15
    while not Path("release-sync").exists():
        if time.monotonic() >= deadline:
            raise SystemExit("sync fixture did not receive release marker")
        time.sleep(0.02)
""",
        encoding="utf-8",
    )
    return [sys.executable, str(hook), str(notmuch_config)]


def watch_notmuch(
    work, env, *, delay_query=None, delay_show=None, hold_tag=None, stream_query=None, hold_body=None,
    fail_reindex=False, arm_body=None,
):
    held_bodies = {hold_body: "release-body"} if isinstance(hold_body, str) else hold_body or {}
    real_notmuch = shutil.which("notmuch", path=env["PATH"])
    if real_notmuch is None:
        raise RuntimeError("notmuch is required for the PTY fixture")
    bin_dir = work / "bin"
    bin_dir.mkdir()
    log = work / "notmuch-calls"
    wrapper = bin_dir / "notmuch"
    wrapper.write_text(
        f"""#!{sys.executable}
import json
import os
import subprocess
import sys
import time
from pathlib import Path

arguments = sys.argv[1:]
with open({str(log)!r}, "a", encoding="utf-8") as calls:
    calls.write(json.dumps(arguments) + "\\n")
delayed = {{"search": {delay_query!r}, "show": {delay_show!r}}}
if any(command in arguments and (
    query in arguments or (command == "show" and query and arguments[-1].endswith(" AND " + query))
) for command, query in delayed.items()):
    time.sleep(6)
if "-unread" in arguments and {hold_tag!r} in arguments:
    released = Path({str(work / 'release-tag')!r})
    deadline = time.monotonic() + 8
    while not released.exists() and time.monotonic() < deadline:
        time.sleep(0.02)
marker = None
arm_body = {str(arm_body) if arm_body else None!r}
if "show" in arguments and "--part=0" in arguments and (
    arm_body is None or Path(arm_body).exists()
):
    marker = next((name for query, name in {held_bodies!r}.items() if query in arguments), None)
if marker is not None:
    released = Path({str(work)!r}) / marker
    released.with_suffix("." + str(os.getpid())).touch()
    deadline = time.monotonic() + 8
    while not released.exists():
        if time.monotonic() >= deadline:
            raise SystemExit("body fixture did not receive release marker")
        time.sleep(0.02)
if {fail_reindex!r} and "new" in arguments:
    print({REINDEX_FAILURE!r}, file=sys.stderr, flush=True)
    raise SystemExit(24)
command = [{real_notmuch!r}, *arguments]
if "search" in arguments and "--output=summary" in arguments and {stream_query!r} in arguments:
    result = subprocess.run(command, check=True, capture_output=True, timeout=5)
    rows = json.loads(result.stdout)
    assert len(rows) == 106
    encoded = [json.dumps(row) for row in rows]
    sys.stdout.write("[" + ",".join(encoded[:40]) + ",")
    sys.stdout.flush()
    released = Path({str(work / 'release-mailbox-stream')!r})
    deadline = time.monotonic() + 12
    while not released.exists():
        if time.monotonic() >= deadline:
            raise SystemExit("stream fixture did not receive release marker")
        time.sleep(0.02)
    sys.stdout.write(",".join(encoded[40:]) + "]\\n")
    sys.stdout.flush()
else:
    os.execv({real_notmuch!r}, command)
""",
        encoding="utf-8",
    )
    wrapper.chmod(0o700)
    return dict(env, PATH=f"{bin_dir}{os.pathsep}{env['PATH']}"), log


def notmuch_calls(log):
    return [
        json.loads(line)
        for line in log.read_text(encoding="utf-8").split("\n")[:-1]
    ]


class Terminal:
    def __init__(self, master):
        self.master = master
        self.output = bytearray()

    def send(self, keys):
        os.write(self.master, keys.encode())

    def resize(self, width, height):
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))

    def read_until(self, find, timeout):
        deadline = time.monotonic() + timeout
        while not (found := find()):
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.master], [], [], remaining)[0]:
                break
            try:
                chunk = os.read(self.master, 65536)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
            if not chunk:
                break
            self.output.extend(chunk)
        return found

    def expect(self, *needles, after=0, timeout=10):
        markers = [needle.encode() if isinstance(needle, str) else needle for needle in needles]
        self.read_until(
            lambda: all(self.output.find(marker, after) >= 0 for marker in markers), timeout,
        )
        missing = [marker for marker in markers if self.output.find(marker, after) < 0]
        if missing:
            raise AssertionError(f"Missing {missing!r} in terminal output {self.output[after:][-3000:]!r}")

    def frames_after(self, after):
        return self.output[after:].split(REDRAW_SCREEN)[1:]

    def expect_frame(self, *needles, after=0, timeout=10):
        markers = [needle.encode() for needle in needles]

        def find():
            return next(
                (frame for frame in self.frames_after(after)
                 if all(marker in frame for marker in markers)),
                None,
            )

        found = self.read_until(find, timeout)
        if found is None:
            raise AssertionError(f"Missing a frame with {needles!r} in {self.output[after:][-3000:]!r}")
        return found


def expect_count(env, query, expected, *, terminal=None):
    deadline = time.monotonic() + 10
    while True:
        result = subprocess.run(
            ["notmuch", "count", query], env=env, check=True,
            capture_output=True, timeout=5,
        )
        actual = int(result.stdout)
        if actual == expected:
            return
        if time.monotonic() >= deadline:
            raise AssertionError(f"{query!r} matched {actual} messages, expected {expected}")
        if terminal is None:
            time.sleep(0.05)
        else:
            terminal.read_until(lambda: False, 0.05)


def open_thread(terminal, open_key):
    start = len(terminal.output)
    terminal.send(open_key)
    terminal.expect("Carta · Message", "Message 1/2", FIRST_BODY, after=start)


def return_to_index(terminal):
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Inbox · 2 threads", after=start)
    if LEAVE_SCREEN in terminal.output[start:]:
        raise AssertionError("Returning from the pager left fullscreen")


def exercise_attachment(terminal, work):
    start = len(terminal.output)
    terminal.send("v")
    terminal.expect("Carta · Attachments", f"{ATTACHMENT_NAME} · application/octet-stream", after=start)

    start = len(terminal.output)
    terminal.send("s")
    terminal.expect(f"Save attachment to path: {ATTACHMENT_NAME}", after=start)
    name = "saved-attachment.bin"
    start = len(terminal.output)
    terminal.send("\x7f" * len(ATTACHMENT_NAME) + name + "\r")
    terminal.expect(f"Saved {name}", after=start)
    saved = work / name
    if saved.read_bytes() != ATTACHMENT_BYTES:
        raise AssertionError("Saved attachment differs from the MIME payload")

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Message", "Message 1/2", FIRST_BODY, after=start)


def exercise_physical_folder(terminal, open_key):
    start = len(terminal.output)
    terminal.send("gf")
    terminal.expect("Carta · Mailboxes", "one · Inbox", "two · Inbox", after=start)

    start = len(terminal.output)
    terminal.send("/two\r\r")
    index = "Carta · two · Inbox · 1 threads"
    terminal.expect(index, THREAD_SUBJECT, after=start)

    start = len(terminal.output)
    terminal.send(open_key)
    terminal.expect("Carta · Message", "Message 1/1", SECOND_BODY, after=start)
    start = len(terminal.output)
    terminal.send("n`")
    terminal.expect("Message-ID: <second@example.test>", after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(index, after=start)


def exercise(terminal, open_key, work, env, writable):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads", DECOY_SUBJECT, THREAD_SUBJECT)

    # Select the older thread so returning to row zero would open a different message.
    terminal.send("j")
    open_thread(terminal, open_key)
    if not writable:
        start = len(terminal.output)
        terminal.send("e")
        terminal.expect("Carta is running in read-only mode", after=start)
        expect_count(env, "tag:to-archive", 0)
        expect_count(env, f"tag:{scoped_move_tag('one/Inbox', 'to-archive')}", 0)
        expect_count(env, f"tag:{scoped_move_tag('two/Inbox', 'to-archive')}", 0)
    if writable:
        expect_count(env, "id:first@example.test AND tag:unread", 0)
        expect_count(env, "id:second@example.test AND tag:unread", 1)

    start = len(terminal.output)
    terminal.send("`")
    terminal.expect("Message-ID: <first@example.test>", after=start)
    start = len(terminal.output)
    terminal.send("`")
    terminal.expect(FIRST_BODY, after=start)
    exercise_attachment(terminal, work)

    start = len(terminal.output)
    terminal.send("n")
    terminal.expect("Message 2/2", SECOND_BODY, after=start)
    if writable:
        expect_count(env, "id:second@example.test AND tag:unread", 0)
        start = len(terminal.output)
        terminal.send("e")
        terminal.expect("[archive]", after=start)
        stage = scoped_move_tag("two/Inbox", "to-archive")
        expect_count(env, f"id:second@example.test AND tag:{stage}", 1)
        expect_count(env, f"tag:{stage}", 1)
        expect_count(env, "tag:to-archive", 0)
        terminal.send("U")
        expect_count(env, "id:second@example.test AND tag:unread", 1)
        start = len(terminal.output)
        terminal.send("p")
        terminal.expect("Message 1/2", FIRST_BODY, after=start)
        start = len(terminal.output)
        terminal.send("n")
        terminal.expect("Message 2/2", SECOND_BODY, after=start)
        expect_count(env, "id:second@example.test AND tag:unread", 0)
        terminal.send("U")
        expect_count(env, "id:second@example.test AND tag:unread", 1)
    start = len(terminal.output)
    return_to_index(terminal)
    if writable:
        start = len(terminal.output)
        terminal.resize(102, 24)
        terminal.expect("Carta · Inbox · 2 threads", "[archive]", after=start)

    if not writable:
        open_thread(terminal, open_key)
        return_to_index(terminal)
        exercise_physical_folder(terminal, open_key)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_reader_ui(terminal):
    terminal.expect(
        ENTER_SCREEN, b"\x1b[?1006h", "Carta · Inbox · 2 threads",
        "Age", "Correspondents", "Msgs", "Subject", DECOY_SUBJECT, THREAD_SUBJECT,
    )
    sent = int(datetime(2025, 1, 1, 12, tzinfo=timezone.utc).timestamp())
    expected_age = (int(time.time()) - sent) // (365 * 24 * 60 * 60)
    text_output = re.sub(rb"\x1b\[[0-9;]*m", b"", terminal.output)
    if not re.search(rb"\b" + str(expected_age).encode() + rb"y\s+Fixture Sender", text_output):
        raise AssertionError("The thread list did not show the fixture's relative age")

    start = len(terminal.output)
    terminal.send("\x1b[<0;6;4M\x1b[<0;6;4m")
    terminal.expect(
        "Carta · Message", THREAD_SUBJECT, "Message 1/2", FIRST_BODY,
        "From: Fixture Sender <fixture@example.test>",
        "To: one@example.test", "Date:", "─" * 10,
        after=start,
    )

    start = len(terminal.output)
    terminal.send("\x1b[<65;6;20M")
    terminal.expect("Reader body row 05", after=start)

    start = len(terminal.output)
    terminal.send("k")
    terminal.expect(f"Subject: {DECOY_SUBJECT}", "Message 1/1", DECOY_BODY, after=start)
    start = len(terminal.output)
    terminal.send("j")
    terminal.expect(f"Subject: {THREAD_SUBJECT}", "Message 1/2", FIRST_BODY, after=start)

    start = len(terminal.output)
    terminal.send("n")
    terminal.expect("Message 2/2", "To: two@example.test", SECOND_BODY, after=start)
    start = len(terminal.output)
    terminal.send("p")
    terminal.expect("Message 1/2", "To: one@example.test", FIRST_BODY, after=start)

    start = len(terminal.output)
    terminal.send("\x1b[B")
    terminal.expect("Reader body row 04", after=start)
    start = len(terminal.output)
    terminal.send("\x1b[A")
    terminal.expect(FIRST_BODY, after=start)
    start = len(terminal.output)
    terminal.send("\x04")
    terminal.expect("Reader body row 05", after=start)
    start = len(terminal.output)
    terminal.send("\x15")
    terminal.expect(FIRST_BODY, after=start)

    start = len(terminal.output)
    terminal.send("P")
    terminal.expect("Carta · Message", "│", "To: one@example.test", after=start)
    start = len(terminal.output)
    terminal.send("P")
    terminal.expect("Carta · Message", "─" * 10, after=start)
    start = len(terminal.output)
    terminal.send("P")
    frame = terminal.expect_frame(
        "Carta · Message", "From: Fixture Sender", "Reader body row 10", after=start,
    )
    if "│".encode() in frame or ("─" * 10).encode() in frame:
        raise AssertionError("Full-screen reader still draws a split divider")
    start = len(terminal.output)
    terminal.send("j")
    terminal.expect("Reader body row 15", after=start)
    start = len(terminal.output)
    terminal.send("k")
    terminal.expect(FIRST_BODY, after=start)

    return_to_index(terminal)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, b"\x1b[?1006l", after=start)


def wait_notmuch_call(log, command, query, after):
    deadline = time.monotonic() + 3
    while not any(
        command in call and (query in call or (command == "show" and call[-1].endswith(" AND " + query)))
        for call in notmuch_calls(log)[after:]
    ):
        if time.monotonic() >= deadline:
            raise AssertionError(f"Carta did not launch {command} for {query!r} promptly")
        time.sleep(0.025)


def watch_for_late_results(terminal, deadline):
    while (remaining := deadline - time.monotonic()) > 0:
        if not select.select([terminal.master], [], [], remaining)[0]:
            break
        chunk = os.read(terminal.master, 65536)
        if not chunk:
            raise AssertionError("Carta exited while waiting for discarded results")
        terminal.output.extend(chunk)


def exercise_responsive_load(terminal, env, log, open_key, slow_thread, decoy_thread):
    unified = "Carta · Inbox · 2 threads"
    first = "Carta · one · Inbox · 2 threads"
    second = "Carta · two · Inbox · 1 threads"
    loading = "Loading two · Inbox… · Esc cancels"
    terminal.expect(ENTER_SCREEN, unified, DECOY_SUBJECT)
    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    started_output = start
    started = time.monotonic()
    terminal.send("gP")
    terminal.expect(loading, after=start, timeout=3)
    wait_notmuch_call(log, 'search', 'folder:"two/Inbox"', begin)

    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect(unified, DECOY_SUBJECT, loading, after=start, timeout=3)

    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect(first, after=start, timeout=3)
    wait_notmuch_call(log, 'search', 'folder:"one/Inbox"', begin)
    if time.monotonic() - started >= 5:
        raise AssertionError("Replacing the query waited for the six-second search")

    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect(loading, after=start, timeout=3)
    wait_notmuch_call(log, 'search', 'folder:"two/Inbox"', begin)
    late_start = len(terminal.output)
    slow_deadline = time.monotonic() + 6.2
    terminal.send("\x1b")
    terminal.expect("Mailbox load cancelled", after=late_start, timeout=3)
    watch_for_late_results(terminal, slow_deadline)
    if second.encode() in terminal.output[started_output:]:
        raise AssertionError("A replaced or canceled query overwrote the active mailbox")

    start = len(terminal.output)
    terminal.resize(100, 24)
    terminal.expect(first, DECOY_SUBJECT, after=start)

    loading_reader = (f"Subject: {THREAD_SUBJECT}", "Loading body…")
    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("j" + open_key)
    terminal.expect("Carta · Message", *loading_reader, after=start, timeout=3)
    wait_notmuch_call(log, "show", slow_thread, begin)
    slow_start = start
    slow_deadline = time.monotonic() + 6.2

    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect("Carta · Message", *loading_reader, after=start, timeout=3)

    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("k")
    terminal.expect(f"Subject: {DECOY_SUBJECT}", DECOY_BODY, after=start, timeout=3)
    wait_notmuch_call(log, "show", decoy_thread, begin)
    if time.monotonic() >= slow_deadline - 1:
        raise AssertionError("Moving to the previous thread waited for the six-second show")

    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("j")
    terminal.expect(*loading_reader, after=start, timeout=3)
    wait_notmuch_call(log, "show", slow_thread, begin)

    start = len(terminal.output)
    terminal.send("\x1b")
    terminal.expect(f"Subject: {DECOY_SUBJECT}", DECOY_BODY, "Message load cancelled", after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(first, after=start, timeout=3)

    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("j" + open_key)
    terminal.expect("Carta · Message", *loading_reader, after=start, timeout=3)
    wait_notmuch_call(log, "show", slow_thread, begin)
    slow_deadline = time.monotonic() + 6.2

    start = len(terminal.output)
    terminal.send("\x1b")
    terminal.expect(first, after=start, timeout=3)

    replacement_start = len(terminal.output)
    terminal.send("k" + open_key)
    terminal.expect(
        "Carta · Message", f"Subject: {DECOY_SUBJECT}", DECOY_BODY,
        after=replacement_start, timeout=3,
    )
    if time.monotonic() >= slow_deadline - 1:
        raise AssertionError("Opening another thread waited for the cancelled six-second show")
    watch_for_late_results(terminal, slow_deadline)
    if FIRST_BODY.encode() in terminal.output[slow_start:]:
        raise AssertionError("A cancelled message load painted stale content")
    expect_count(env, "id:first@example.test AND tag:unread", 1)

    start = len(terminal.output)
    terminal.resize(106, 26)
    terminal.expect("Carta · Message", DECOY_BODY, after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(first, after=start)

    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect(loading, after=start, timeout=3)
    wait_notmuch_call(log, "search", 'folder:"two/Inbox"', begin)
    start = len(terminal.output)
    terminal.send("\t")
    terminal.expect(unified, after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect(first, after=start, timeout=3)
    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect(loading, after=start, timeout=3)
    wait_notmuch_call(log, "search", 'folder:"two/Inbox"', begin)
    start = len(terminal.output)
    terminal.send("/")
    terminal.expect("Limit (Notmuch query)", after=start, timeout=3)
    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("id:decoy@example.test\r")
    wait_notmuch_call(log, "search", '(folder:"one/Inbox") AND (id:decoy@example.test)', begin)
    terminal.expect("Carta · one · Inbox · 1 threads", after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_streaming_mailbox(terminal, open_key, work):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 107 threads", "Stream thread 105")
    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect("Carta · one · Inbox · 2 threads", DECOY_SUBJECT, after=start)

    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect("Carta · two · Inbox · 32+ threads", "Stream thread 105", after=start)

    release = work / "release-mailbox-stream"
    if release.exists():
        raise AssertionError("The first batch rendered after the remainder was released")
    start = len(terminal.output)
    terminal.send("G")
    terminal.expect("Stream thread 074", after=start)
    if "Carta · two · Inbox · 106 threads".encode() in terminal.output:
        raise AssertionError("Carta rendered a final thread count while the stream was held")

    start = len(terminal.output)
    release.touch()
    terminal.expect("Carta · two · Inbox · 106 threads", after=start)
    start = len(terminal.output)
    terminal.send(open_key)
    terminal.expect(
        "Carta · Message", "Subject: Stream thread 074", "Stream fixture body 074",
        after=start,
    )

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · two · Inbox · 106 threads", after=start)

    first_mailbox = "Carta · one · Inbox · 2 threads"
    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect(first_mailbox, after=start)
    release.unlink()
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect("Carta · two · Inbox · 32+ threads", after=start)
    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect(first_mailbox, after=start)
    release.touch()
    watch_for_late_results(terminal, time.monotonic() + 1)
    if "Carta · two · Inbox · 106 threads".encode() in terminal.output[start:]:
        raise AssertionError("An abandoned partial stream overwrote the replacement mailbox")
    start = len(terminal.output)
    terminal.resize(102, 26)
    terminal.expect(first_mailbox, DECOY_SUBJECT, after=start)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_refresh(terminal, open_key, work, env, log):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads", DECOY_SUBJECT, THREAD_SUBJECT)
    start = len(terminal.output)
    terminal.send("j")
    terminal.expect(THREAD_SUBJECT, after=start)

    inbox = work / "mail" / "one" / "Inbox"
    write_message(
        inbox, "refresh", "one@example.test", REFRESH_SUBJECT, 8,
        "Maildir delivery predates external indexing.",
    )
    next_calls = len(notmuch_calls(log))
    deadline = time.monotonic() + 5
    while not any("search" in call for call in notmuch_calls(log)[next_calls:]):
        if time.monotonic() >= deadline:
            raise AssertionError("The timed refresh did not query the index")
        time.sleep(0.05)

    expect_count(env, "id:refresh@example.test", 0)
    while select.select([terminal.master], [], [], 0)[0]:
        terminal.output.extend(os.read(terminal.master, 65536))
    if REFRESH_SUBJECT.encode() in terminal.output:
        raise AssertionError("The timed refresh displayed an unindexed message")

    start = len(terminal.output)
    subprocess.run(
        ["notmuch", "new", "--no-hooks"],
        cwd=work, env=env, check=True, capture_output=True, timeout=10,
    )
    terminal.expect("Carta · Inbox · 3 threads", REFRESH_SUBJECT, after=start)
    open_thread(terminal, open_key)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Inbox · 3 threads", after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)
    if any("new" in call for call in notmuch_calls(log)):
        raise AssertionError("The timed refresh ran notmuch new")


def exercise_responsive_reader(terminal, open_key, work, env, log):
    first_query = 'id:"first@example.test"'
    second_query = 'id:"second@example.test"'
    second_id = "id:second@example.test"
    loading = "Loading body…"
    footer = "Loading message… · Esc cancels"
    blocked = "Wait for the selected message to load or press Esc"

    def check_pending_frames(after):
        pending = (b"Message 2/2", loading.encode())
        first = FIRST_BODY.encode()
        second = SECOND_BODY.encode()
        acknowledged = False
        for frame in terminal.frames_after(after):
            acknowledged = acknowledged or all(marker in frame for marker in pending)
            if second in frame or (acknowledged and first in frame):
                raise AssertionError("Carta painted a message body while the second body was pending")
        if not acknowledged:
            raise AssertionError("The reader did not display the pending second message")

    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads", THREAD_SUBJECT)
    terminal.send("j")
    open_thread(terminal, open_key)
    expect_count(env, "id:first@example.test AND tag:unread", 0)

    calls = notmuch_calls(log)
    thread_calls = [
        call for call in calls
        if "show" in call and "--entire-thread=true" in call
    ]
    if not thread_calls or any("--body=false" not in call for call in thread_calls):
        raise AssertionError("Opening the thread fetched full bodies in its header query")
    body_calls = [call for call in calls if "show" in call and "--part=0" in call]
    if len(body_calls) != 1 or first_query not in body_calls[0]:
        raise AssertionError(f"Opening the thread fetched unselected message bodies: {body_calls!r}")

    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    pending_start = start
    terminal.send("n")
    terminal.expect_frame("Message 2/2", loading, footer, after=start, timeout=3)
    wait_notmuch_call(log, "show", second_query, begin)

    start = len(terminal.output)
    terminal.resize(110, 27)
    terminal.expect_frame("Message 2/2", loading, footer, after=start, timeout=3)

    before = set(notmuch_json(env, "tags", second_id))
    start = len(terminal.output)
    terminal.send("e")
    terminal.expect(blocked, after=start, timeout=3)
    start = len(terminal.output)
    terminal.resize(106, 26)
    terminal.expect_frame("Message 2/2", loading, blocked, after=start, timeout=3)
    check_pending_frames(pending_start)
    if set(notmuch_json(env, "tags", second_id)) != before:
        raise AssertionError("Triage mutated the second message while its body was pending")
    stage = scoped_move_tag("two/Inbox", "to-archive")
    expect_count(env, f"{second_id} AND tag:{stage}", 0)

    start = len(terminal.output)
    terminal.send("p")
    terminal.expect("Message 1/2", FIRST_BODY, after=start, timeout=3)

    begin = len(notmuch_calls(log))
    start = len(terminal.output)
    terminal.send("n")
    terminal.expect_frame("Message 2/2", loading, footer, after=start, timeout=3)
    wait_notmuch_call(log, "show", second_query, begin)
    check_pending_frames(start)
    start = len(terminal.output)
    (work / "release-body").touch()
    terminal.expect(SECOND_BODY, after=start, timeout=3)

    return_to_index(terminal)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_removed_reader_copy(terminal, open_key, work, env):
    second = "id:second@example.test"
    terminal.expect("Carta · Inbox · 2 threads", after=0)
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect("Carta · two · Inbox · 1 threads", after=start)
    start = len(terminal.output)
    terminal.send(open_key)
    terminal.expect("Message 1/2", SECOND_BODY, after=start)
    expect_count(env, f"{second} AND tag:unread", 0)
    start = len(terminal.output)
    terminal.send("n")
    terminal.expect("Message 2/2", "Later physical Inbox reply", after=start)
    expect_count(env, "id:later-physical@example.test AND tag:unread", 0)

    folder = work / "mail" / "two" / "Inbox"
    local = next(Path(file) for file in notmuch_json(env, "files", second)
                 if Path(file).parent.parent == folder)
    local.unlink()
    subprocess.run(["notmuch", "new", "--no-hooks"], env=env, cwd=work, check=True, capture_output=True, timeout=5)
    subprocess.run(["notmuch", "tag", "+unread", "--", second], env=env, cwd=work, check=True, capture_output=True, timeout=5)

    start = len(terminal.output)
    terminal.send("p")
    terminal.expect("message no longer has a file in the selected physical mailbox", after=start)
    start = len(terminal.output)
    terminal.resize(104, 25)
    terminal.expect("Message 2/2", "Later physical Inbox reply", after=start)
    expect_count(env, f"{second} AND tag:unread", 1)
    terminal.send("qq")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_background_read_mark(terminal, open_key, work, env, log):
    terminal.expect("Carta · Inbox · 2 threads")
    terminal.send("j" + open_key)
    terminal.expect("Carta · Message", FIRST_BODY, "Marking read…", timeout=3)
    message = 'id:"first@example.test"'
    wait_notmuch_call(log, "tag", message, 0)
    expect_count(env, "id:first@example.test AND tag:unread", 1)

    start = len(terminal.output)
    terminal.resize(110, 27)
    terminal.expect(FIRST_BODY, after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("e")
    terminal.expect("Waiting for Notmuch to finish marking read…", after=start, timeout=3)
    stage = scoped_move_tag("one/Inbox", "to-archive")
    expect_count(env, f"id:first@example.test AND tag:{stage}", 0)
    start = len(terminal.output)
    terminal.send("\x1b")
    terminal.expect("Queued operation cancelled", after=start)
    start = len(terminal.output)
    terminal.send("e")
    terminal.expect("Waiting for Notmuch to finish marking read…", after=start)
    start = len(terminal.output)
    terminal.send("eP")
    terminal.expect("Reading pane on the right", after=start)
    start = len(terminal.output)
    (work / "release-tag").touch()
    terminal.expect("Message 2/2", SECOND_BODY, after=start)
    expect_count(env, "id:first@example.test AND tag:unread", 0)
    expect_count(env, f"id:first@example.test AND tag:{stage}", 1)
    expect_count(env, f"id:second@example.test AND tag:{stage}", 0)

    return_to_index(terminal)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def begin_sync(terminal):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads", DECOY_SUBJECT, THREAD_SUBJECT)
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect("Carta · two · Inbox · 1 threads", after=start)
    started = len(terminal.output)
    terminal.send("\x12")
    terminal.expect("Synchronizing mail…", after=started, timeout=3)
    return started


def verify_sync_calls(work, env, log, reindexes):
    calls = (work / "sync-calls").read_text().splitlines()
    if calls != [repr(env["NOTMUCH_CONFIG"])]:
        raise AssertionError(f"Expected one sync with the configured Notmuch path, got {calls!r}")
    attempted = sum("new" in call for call in notmuch_calls(log))
    if attempted != reindexes:
        raise AssertionError(f"Expected {reindexes} reindex attempts, got {attempted}")


def exit_after_background_sync(terminal, started):
    if LEAVE_SCREEN in terminal.output[started:] or ENTER_SCREEN in terminal.output[started:]:
        raise AssertionError("Background sync handed off the terminal")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_sync(terminal, work, env, log):
    expect_count(env, "id:synced@example.test", 0)
    started = begin_sync(terminal)
    terminal.expect("Carta · Inbox · 3 threads", SYNC_SUBJECT, after=started)
    expect_count(env, 'id:synced@example.test AND folder:"one/Inbox"', 1)
    verify_sync_calls(work, env, log, reindexes=1)
    exit_after_background_sync(terminal, started)


def exercise_gated_sync(terminal, open_key, work, env, log):
    started = begin_sync(terminal)
    waiting = work / "sync-waiting"
    deadline = time.monotonic() + 3
    while not waiting.exists():
        if time.monotonic() >= deadline:
            raise AssertionError("The fake sync did not pause at its release marker")
        time.sleep(0.02)
    expect_count(env, "id:synced@example.test", 0)
    verify_sync_calls(work, env, log, reindexes=0)

    physical = "Carta · one · Inbox · 2 threads"
    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect(physical, DECOY_SUBJECT, after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("\x12")
    terminal.expect("Mail sync already running", after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("$")
    terminal.expect("Mail sync is running", after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Mail sync is running. Quit after it finishes", after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("j" + open_key)
    terminal.expect("Carta · Message", "Message 1/1", FIRST_BODY, after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("L")
    terminal.expect("Carta · Links", FIXTURE_URL, after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Message", FIRST_BODY, after=start, timeout=3)
    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect("Carta · Message", FIRST_BODY, after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("e")
    terminal.expect("Mail sync is running", after=start, timeout=3)

    stage = scoped_move_tag("one/Inbox", "to-archive")
    expect_count(env, f"id:first@example.test AND tag:{stage}", 0)
    expect_count(env, "id:first@example.test AND tag:unread", 1)
    expect_count(env, "id:synced@example.test", 0)
    verify_sync_calls(work, env, log, reindexes=0)
    before_release = notmuch_calls(log)
    if any("tag" in call for call in before_release):
        raise AssertionError("A tag mutation started before the sync was released")

    start = len(terminal.output)
    (work / "release-sync").touch()
    terminal.expect("Mail synchronized", after=start)
    expect_count(env, 'id:synced@example.test AND folder:"one/Inbox"', 1)
    expect_count(env, "id:first@example.test AND tag:unread", 0)
    expect_count(env, f"id:first@example.test AND tag:{stage}", 0)
    calls = notmuch_calls(log)[len(before_release):]
    mutation_order = [
        "reindex" if "new" in call else "mark-read"
        for call in calls
        if "new" in call or ("tag" in call and "-unread" in call)
    ]
    if mutation_order != ["reindex", "mark-read"]:
        raise AssertionError(f"Sync and read-state writes ran out of order: {mutation_order!r}")
    if "Carta · Inbox · 3 threads".encode() in terminal.output[start:]:
        raise AssertionError("Finishing sync replaced the browsed physical mailbox")

    start = len(terminal.output)
    terminal.resize(110, 28)
    terminal.expect("Carta · Message", FIRST_BODY, SYNC_SUBJECT, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · one · Inbox · 3 threads", after=start)
    verify_sync_calls(work, env, log, reindexes=1)
    exit_after_background_sync(terminal, started)


def exercise_failed_sync(terminal, work, env, log, *, fail_reindex):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads")
    start = len(terminal.output)
    terminal.resize(200, 26)
    terminal.expect("Carta · Inbox · 2 threads", after=start)
    started = begin_sync(terminal)
    phase = "Mail synchronized but reindexing failed" if fail_reindex else "Mail sync failed"
    error = REINDEX_FAILURE if fail_reindex else SYNC_FAILURE
    terminal.expect(phase, error, after=started)
    expect_count(env, "id:synced@example.test", 0)
    file_delivered = (work / "mail" / "one" / "Inbox" / "new" / "synced").is_file()
    if file_delivered != fail_reindex:
        raise AssertionError("The failure fixture delivered mail at the wrong stage")
    if "Carta · Inbox · 3 threads".encode() in terminal.output[started:]:
        raise AssertionError("A failed sync displayed the success mailbox")
    verify_sync_calls(work, env, log, reindexes=int(fail_reindex))
    exit_after_background_sync(terminal, started)


def expect_background_moves(terminal, started):
    output = terminal.output[started:]
    if LEAVE_SCREEN in output or ENTER_SCREEN in output:
        raise AssertionError("Applying pending moves handed off the terminal")
    if MOVE_HOOK_OUTPUT.encode() in output:
        raise AssertionError("The move hook wrote its output to the terminal")


def exercise_archive(terminal, open_key, work, env, *, mode):
    index = "Carta · Inbox · 2 threads"
    terminal.expect(ENTER_SCREEN, index, DECOY_SUBJECT, THREAD_SUBJECT)
    terminal.send("j")
    open_thread(terminal, open_key)
    start = len(terminal.output)
    terminal.send("n")
    terminal.expect("Message 2/2", SECOND_BODY, after=start)

    terminal.send("e")
    stage = scoped_move_tag("two/Inbox", "to-archive")
    expect_count(env, f"id:second@example.test AND tag:{stage}", 1)
    expect_count(env, "tag:to-archive", 0)
    expect_count(env, 'id:second@example.test AND folder:"two/Inbox"', 1)
    report = work / "archive-hook.json"
    if report.exists():
        raise AssertionError("Staging archive ran the move hook")

    started = len(terminal.output)
    terminal.send("A")
    if mode == "gated":
        terminal.expect("Applying pending moves…", after=started, timeout=3)
        try:
            exercise_gated_archive(terminal, open_key, work, env)
        finally:
            (work / "release-archive").touch()
        terminal.expect("Pending moves applied", after=started)
        start = len(terminal.output)
        terminal.resize(110, 28)
        terminal.expect("Carta · Message", FIRST_BODY, after=start)
        start = len(terminal.output)
        terminal.send("q")
        terminal.expect("Carta · one · Inbox · 2 threads", after=start)
    elif mode == "fail":
        terminal.expect("Automatic move rules failed", after=started)
        expect_count(env, 'id:filed-by-hook@example.test AND folder:"one/Inbox"', 1)
    else:
        terminal.expect("Pending moves applied", index, after=started)

    observed = json.loads(report.read_text())
    if (
        not observed["archive_exists"]
        or observed["originals"]
        or len(observed["second"]) != 1
        or not observed["second"][0].startswith("two/Archive/")
    ):
        raise AssertionError(f"Move hook observed archive before it was complete: {observed}")
    expect_count(env, 'id:second@example.test AND folder:"two/Archive"', 1)
    expect_count(env, f"id:second@example.test AND tag:{stage}", 0)
    expect_count(env, "tag:to-archive", 0)
    expect_count(env, 'id:second@example.test AND folder:"two/Inbox"', 0)
    expect_count(env, 'id:first@example.test AND folder:"one/Inbox"', 1)

    expect_background_moves(terminal, started)
    if mode == "fail":
        start = len(terminal.output)
        terminal.send("q")
        terminal.expect("Carta · Inbox · 3 threads", MOVE_HOOK_SUBJECT, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_gated_archive(terminal, open_key, work, env):
    waiting = work / "archive-waiting"
    deadline = time.monotonic() + 3
    while not waiting.exists():
        if time.monotonic() >= deadline:
            raise AssertionError("The fake move hook did not pause at its release marker")
        time.sleep(0.02)
    expect_count(env, 'id:second@example.test AND folder:"two/Archive"', 1)
    expect_count(env, 'id:second@example.test AND folder:"two/Inbox"', 0)

    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect("Carta · Message", SECOND_BODY, "Applying pending moves…", after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("A")
    terminal.expect("Pending moves already running", after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("e")
    terminal.expect("Try again after it finishes", after=start, timeout=3)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Inbox · 2 threads", after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Quit after it finishes", after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect("Carta · one · Inbox · 2 threads", DECOY_SUBJECT, after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("j" + open_key)
    terminal.expect("Carta · Message", "Message 1/1", FIRST_BODY, after=start, timeout=3)


def scoped_move_tag(inbox, route):
    return f"carta-move-{hashlib.sha256(inbox.encode()).hexdigest()}-{route}"


def notmuch_json(env, output, query):
    result = subprocess.run(
        ["notmuch", "search", f"--output={output}", "--format=json", query],
        env=env, check=True, capture_output=True, timeout=5,
    )
    return json.loads(result.stdout)


def move_snapshot(env, query):
    return {
        Path(path): Path(path).read_bytes()
        for path in notmuch_json(env, "files", query)
    }, set(notmuch_json(env, "tags", query))


def exercise_scoped_trash_and_spam(terminal, env):
    duplicate = "id:second@example.test"
    stage = scoped_move_tag("two/Inbox", "to-trash")
    expect_count(env, f"{duplicate} AND tag:unread", 1)
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect("Carta · two · Inbox · 1 threads", after=start)
    terminal.send("#")
    expect_count(env, f"{duplicate} AND tag:{stage}", 1)
    expect_count(env, f"{duplicate} AND tag:unread", 1)

    start = len(terminal.output)
    terminal.send("gG")
    terminal.expect("Carta · one · Inbox · 2 threads", after=start)
    terminal.send("j!")
    expect_count(env, f"{duplicate} AND tag:spam-review", 1)
    expect_count(env, f"{duplicate} AND tag:{stage}", 1)

    subprocess.run(
        [
            "notmuch", "tag", "+unread", "-spam-review", f"-{stage}", "--",
            "id:first@example.test OR id:second@example.test",
        ],
        env=env, check=True, capture_output=True, timeout=5,
    )
    expect_count(env, f"tag:{stage}", 0)
    expect_count(env, "tag:spam-review", 0)
    start = len(terminal.output)
    terminal.send("gi")
    terminal.expect("Carta · Inbox · 2 threads", after=start)


def exercise_move_safety(terminal, open_key, work, env):
    inbox = "Carta · Inbox · 2 threads"
    physical = "Carta · two · Inbox · 1 threads"
    refusal = "message has copies in multiple account inboxes"
    query = "id:second@example.test"
    terminal.expect(ENTER_SCREEN, inbox, THREAD_SUBJECT)
    exercise_scoped_trash_and_spam(terminal, env)
    first_before = move_snapshot(env, "id:first@example.test")
    duplicate_before = move_snapshot(env, query)

    start = len(terminal.output)
    terminal.send("je")
    terminal.expect(refusal, after=start)
    if (
        move_snapshot(env, "id:first@example.test") != first_before
        or move_snapshot(env, query) != duplicate_before
    ):
        raise AssertionError("Refused unified staging changed a thread copy or tags")

    start = len(terminal.output)
    terminal.send("?")
    terminal.expect("Carta · Keyboard shortcuts", after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(inbox, after=start)

    start = len(terminal.output)
    terminal.resize(160, 25)
    terminal.expect(inbox, after=start)
    subprocess.run(
        ["notmuch", "tag", "+to-archive", "--", query],
        env=env, check=True, capture_output=True, timeout=5,
    )
    start = len(terminal.output)
    terminal.send("A")
    terminal.expect(
        "Could not apply staged moves",
        "has legacy move tags and copies in multiple account inboxes",
        after=start,
    )
    if move_snapshot(env, query) != (duplicate_before[0], duplicate_before[1] | {"to-archive"}):
        raise AssertionError("Refused legacy archive changed a copy or message tags")
    if (work / "archive-hook.json").exists() or LEAVE_SCREEN in terminal.output[start:]:
        raise AssertionError("Refused legacy archive reached the automatic move hook")
    subprocess.run(
        ["notmuch", "tag", "-to-archive", "--", query],
        env=env, check=True, capture_output=True, timeout=5,
    )
    expect_count(env, "tag:to-archive", 0)

    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect(physical, THREAD_SUBJECT, after=start)
    start = len(terminal.output)
    terminal.send(open_key)
    terminal.expect("Message 1/1", SECOND_BODY, after=start)
    expect_count(env, f"{query} AND tag:unread", 0)
    original_files, original_tags = move_snapshot(env, query)
    expected_folders = {work / "mail" / account / "Inbox" for account in ("one", "two")}
    if len(original_files) != 2 or {path.parent.parent for path in original_files} != expected_folders:
        raise AssertionError("The fixture must have two indexed copies in separate Inbox folders")

    start = len(terminal.output)
    terminal.send("l")
    terminal.expect("Carta · Move to folder", "two · Archive", after=start)
    second_inbox = work / "mail" / "two" / "Inbox"
    source = next(path for path in original_files if path.parent.parent == second_inbox)
    held = work / "original-maildir-file"
    source.rename(held)
    replacement = b"Subject: replacement fixture message\n\nDistinct replacement.\n"
    source.write_bytes(replacement)
    try:
        start = len(terminal.output)
        terminal.send("jjj\r")
        terminal.expect("selected Maildir file changed before filing", after=start)
        if source.read_bytes() != replacement or held.read_bytes() != original_files[source]:
            raise AssertionError("Refused filing changed the original or replacement bytes")
        if list((work / "mail" / "two" / "Archive").glob("*/*")):
            raise AssertionError("Refused filing created an Archive file")
    finally:
        held.replace(source)

    start = len(terminal.output)
    terminal.send("/")
    terminal.expect("Filter mailboxes", after=start)
    start = len(terminal.output)
    terminal.send("Projects\r")
    terminal.expect("Projects", after=start)
    discovered = work / "mail" / "Projects"
    original_folder = work / "original-projects"
    outside = work / "outside-mail-root"
    create_maildir(outside)
    discovered.rename(original_folder)
    discovered.symlink_to(outside, target_is_directory=True)
    try:
        start = len(terminal.output)
        terminal.send("\r")
        terminal.expect("destination folder changed or is not a directory", after=start)
        if list(outside.glob("*/*")):
            raise AssertionError("Refused filing wrote through the replacement symlink")
        if move_snapshot(env, query) != (original_files, original_tags):
            raise AssertionError("Refused symlink filing changed a copy or message tags")
    finally:
        discovered.unlink()
        original_folder.replace(discovered)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Message", after=start)
    stage = scoped_move_tag("two/Inbox", "to-archive")
    start = len(terminal.output)
    terminal.send("e")
    terminal.expect("[archive]", after=start)
    expect_count(env, f"{query} AND tag:{stage}", 1)
    if move_snapshot(env, query) != (original_files, original_tags | {stage}):
        raise AssertionError("Staging the physical copy changed its files or unrelated tags")
    if (work / "archive-hook.json").exists():
        raise AssertionError("Staging the physical copy ran the automatic move hook")

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(physical, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_scoped_archive_after_restart(terminal, work, env):
    inbox = "Carta · Inbox · 2 threads"
    query = "id:second@example.test"
    root = work / "mail"
    stage = scoped_move_tag("two/Inbox", "to-archive")
    terminal.expect(ENTER_SCREEN, inbox)
    expect_count(env, f"{query} AND tag:{stage}", 1)
    original_files, staged_tags = move_snapshot(env, query)
    keep = next(path for path in original_files if path.parent.parent == root / "one" / "Inbox")
    move = next(path for path in original_files if path.parent.parent == root / "two" / "Inbox")

    start = len(terminal.output)
    terminal.send("A")
    terminal.expect("Pending moves applied", after=start)
    report = json.loads((work / "archive-hook.json").read_text())
    if not report["archive_exists"] or report["originals"]:
        raise AssertionError(f"Automatic hook ran before scoped archive: {report}")
    current_files, current_tags = move_snapshot(env, query)
    archived = [path for path in current_files if path.parent.parent == root / "two" / "Archive"]
    if (
        len(current_files) != 2
        or len(archived) != 1
        or current_files[archived[0]] != original_files[move]
        or current_files.get(keep) != original_files[keep]
        or move.exists()
    ):
        raise AssertionError("Scoped archive failed to move only the selected account copy")
    if current_tags != staged_tags - {stage}:
        raise AssertionError("Scoped archive failed to consume only its own staging tag")

    resized = len(terminal.output)
    terminal.resize(102, 25)
    terminal.expect(inbox, after=resized)
    expect_background_moves(terminal, start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_navigation(terminal, open_key, work, env):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads", DECOY_SUBJECT, THREAD_SUBJECT)
    terminal.send("j")
    open_thread(terminal, open_key)

    start = len(terminal.output)
    terminal.send("L")
    terminal.expect("Carta · Links", FIXTURE_URL, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Message", "Message 1/2", FIRST_BODY, after=start)
    return_to_index(terminal)

    start = len(terminal.output)
    terminal.send("gf")
    terminal.expect("Carta · Mailboxes", "one · Inbox", "two · Inbox", "Projects", after=start)
    start = len(terminal.output)
    terminal.send("/")
    terminal.expect("Filter mailboxes", after=start)
    start = len(terminal.output)
    terminal.send("Projects\r")
    terminal.expect("Projects", after=start)
    if b"one \xc2\xb7 Inbox" in terminal.output[start:] or b"two \xc2\xb7 Inbox" in terminal.output[start:]:
        raise AssertionError("Filtered mailbox picker still lists configured Inbox rows")

    start = len(terminal.output)
    terminal.send("\r")
    terminal.expect("Carta · Projects · 1 threads", PROJECT_SUBJECT, after=start)

    research = work / "mail" / "Research"
    create_maildir(research)
    write_message(
        research, "research", "one@example.test", RESEARCH_SUBJECT, 5,
        "Research folder created after Carta started.",
    )
    subprocess.run(
        ["notmuch", "new", "--no-hooks"],
        cwd=work, env=env, check=True, capture_output=True, timeout=10,
    )
    start = len(terminal.output)
    terminal.send("gf")
    terminal.expect("Carta · Mailboxes", "Projects", "Research", after=start)
    start = len(terminal.output)
    terminal.send("/")
    terminal.expect("Filter mailboxes", after=start)
    start = len(terminal.output)
    terminal.send("Research\r")
    terminal.expect("Research", after=start)
    start = len(terminal.output)
    terminal.send("\r")
    terminal.expect("Carta · Research · 1 threads", RESEARCH_SUBJECT, after=start)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def expect_editor_return(
    terminal, start, *, subject=COMPOSE_SUBJECT, body=COMPOSE_BODY, account="one",
):
    terminal.expect(
        LEAVE_SCREEN, EDITOR_MARKER, ENTER_SCREEN,
        f"Carta · Compose · {account}", subject, body,
        after=start,
    )
    leave = terminal.output.index(LEAVE_SCREEN, start)
    edited = terminal.output.index(EDITOR_MARKER.encode(), start)
    entered = terminal.output.index(ENTER_SCREEN, start)
    if not leave < edited < entered:
        raise AssertionError("The editor did not run between fullscreen sessions")


def exercise_drafts(terminal, open_key, writable):
    listing = "Carta · Drafts · 1 threads"
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads")
    start = len(terminal.output)
    terminal.send("gd")
    terminal.expect(listing, DRAFT_SUBJECT, after=start)

    opened = len(terminal.output)
    terminal.send(open_key)
    if writable:
        expect_editor_return(terminal, opened)
        start = len(terminal.output)
        terminal.send("d")
        terminal.expect("Type discard to close the draft editor", after=start)
        start = len(terminal.output)
        terminal.send("discard\r")
    else:
        terminal.expect("Carta · Message", DRAFT_SUBJECT, DRAFT_BODY, after=opened)
        start = len(terminal.output)
        terminal.send("`")
        terminal.expect(DRAFT_HEADER, DRAFT_BODY, after=start)
        start = len(terminal.output)
        terminal.send("q")
    terminal.expect(listing, after=start)
    if not writable and (
        EDITOR_MARKER.encode() in terminal.output[opened:] or LEAVE_SCREEN in terminal.output[opened:]
    ):
        raise AssertionError("Opening Drafts read-only handed off to the editor")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_compose(terminal, work):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads")

    start = len(terminal.output)
    terminal.send("gA")
    terminal.expect("Unknown key sequence", after=start)
    if (work / "move-called").exists():
        raise AssertionError("Invalid g A sequence invoked the move command")

    start = len(terminal.output)
    terminal.send("c")
    expect_editor_return(terminal, start)

    confirm_send(terminal, work, "Carta · Inbox · 2 threads")

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_account_display_name(terminal, work):
    listing = "Carta · two · Inbox · 1 threads"
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads")
    start = len(terminal.output)
    terminal.send("gP")
    terminal.expect(listing, after=start)

    editable_parser = Parser(policy=policy.default)
    transport_parser = BytesParser(policy=policy.default)
    for key, action, subject_prefix in (
        ("c", "compose", ""),
        ("r", "reply", "Re:"),
        ("a", "reply-all", "Re:"),
        ("f", "forward", "Fwd:"),
    ):
        start = len(terminal.output)
        terminal.send(key)
        expect_editor_return(terminal, start, account="two")
        editable = (work / "editable.eml").read_text(encoding="utf-8")
        draft = editable_parser.parsestr(editable, headersonly=True)
        subject = str(draft["Subject"])
        if not (subject.startswith(subject_prefix) if subject_prefix else subject == ""):
            raise AssertionError(f"Unexpected {action} draft subject: {subject!r}")
        verify_display_name(draft, f"editable {action}")

        confirm_send(terminal, work, listing)
        sent = transport_parser.parsebytes((work / "submitted.eml").read_bytes())
        verify_display_name(sent, f"submitted {action}")
        calls = work / "send-calls"
        if calls.read_text().splitlines() != ["two"]:
            raise AssertionError(f"{action} did not use the selected account's transport")
        calls.unlink()

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def verify_display_name(message, context):
    from_headers = message.get_all("From", [])
    addresses = from_headers[0].addresses if len(from_headers) == 1 else ()
    identities = [(address.display_name, address.addr_spec) for address in addresses]
    if identities != [(ACCOUNT_DISPLAY_NAME, "two@example.test")]:
        raise AssertionError(f"Unexpected From identity for {context}: {identities!r}")


def create_display_name_fixture(work):
    profile, env = create_fixture(
        work, compose=True, account_display_names={"two": ACCOUNT_DISPLAY_NAME},
    )
    (work / "editor.py").write_text(
        f'''import re
from pathlib import Path
import sys

draft = Path(sys.argv[1])
original = draft.read_bytes()
Path("editable.eml").write_bytes(original)
headers, _, body = original.decode("utf-8").partition("\\n\\n")
headers = re.sub(r"(?im)^To:.*(?:\\n[ \\t].*)*", "To: fixture-recipient@example.test", headers)
headers = re.sub(r"(?im)^Subject:.*(?:\\n[ \\t].*)*", "Subject: {COMPOSE_SUBJECT}", headers)
draft.write_text(headers + "\\n\\n{COMPOSE_BODY}\\n\\n" + body, encoding="utf-8")
print({EDITOR_MARKER!r}, flush=True)
''',
        encoding="utf-8",
    )
    return profile, env


def begin_gated_send(terminal, work):
    terminal.expect(ENTER_SCREEN, "Carta · Inbox · 2 threads")
    start = len(terminal.output)
    terminal.send("c")
    expect_editor_return(terminal, start)
    start = len(terminal.output)
    terminal.send("y")
    terminal.expect("Type yes to send", after=start)
    if (work / "send-calls").exists():
        raise AssertionError("Fake transport ran before confirmation")
    fullscreen_start = len(terminal.output)
    terminal.send("yes\r")
    terminal.expect("Sending message…", after=fullscreen_start, timeout=3)
    deadline = time.monotonic() + 3
    while not (work / "sender-waiting").exists():
        if time.monotonic() >= deadline:
            raise AssertionError("Confirmed send did not reach the fake sender")
        time.sleep(0.02)

    if (work / "send-calls").read_text().splitlines() != ["one"]:
        raise AssertionError("Confirmed send did not invoke exactly one account transport")
    state = work / "state" / "carta" / "submissions"
    recovery = list(state.iterdir())
    if len(recovery) != 1:
        raise AssertionError(f"Expected one durable recovery file during submission, got {recovery!r}")
    path = recovery[0]
    if stat.S_IMODE(path.stat().st_mode) != 0o600 or path.read_bytes() != (work / "submitted.eml").read_bytes():
        raise AssertionError("Durable recovery is not private or differs from submitted bytes")
    return fullscreen_start, path


def exercise_background_send(terminal, open_key, work, env, log):
    blocked = "Message delivery is still running"
    started, recovery = begin_gated_send(terminal, work)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Inbox · 2 threads", after=start, timeout=3)
    for key, move in (("c", "j"), ("$", "k"), ("\x12", "j"), ("q", None)):
        start = len(terminal.output)
        terminal.send(key)
        terminal.expect(blocked, after=start, timeout=3)
        if move is not None:
            start = len(terminal.output)
            terminal.send(move)
            terminal.expect("Sending message…", after=start, timeout=3)

    open_thread(terminal, open_key)
    start = len(terminal.output)
    terminal.resize(108, 27)
    terminal.expect("Carta · Message", FIRST_BODY, "Sending message…", after=start, timeout=3)
    start = len(terminal.output)
    terminal.send("e")
    terminal.expect(blocked, after=start, timeout=3)
    stage = scoped_move_tag("one/Inbox", "to-archive")
    expect_count(env, f"id:first@example.test AND tag:{stage}", 0)
    if (work / "sync-calls").exists() or any("new" in call for call in notmuch_calls(log)):
        raise AssertionError("Delivery permitted a concurrent sync hook or reindex")
    if any((work / "mail" / "one" / "Sent").glob("cur/*")):
        raise AssertionError("Carta filed a successful Sent copy before transport returned")

    start = len(terminal.output)
    (work / "release-send").touch()
    terminal.expect("Message sent", after=start)
    start = len(terminal.output)
    terminal.resize(110, 28)
    terminal.expect("Carta · Message", FIRST_BODY, after=start)
    if recovery.exists():
        raise AssertionError("Successful submission left a recovery file")
    if LEAVE_SCREEN in terminal.output[started:] or ENTER_SCREEN in terminal.output[started:]:
        raise AssertionError("Background send handed off the terminal")

    return_to_index(terminal)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_background_send_failure(terminal, work):
    started, recovery = begin_gated_send(terminal, work)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Inbox · 2 threads", after=start, timeout=3)
    start = len(terminal.output)
    (work / "release-send").touch()
    terminal.expect("submission outcome is unknown", after=start)

    opened = len(terminal.output)
    terminal.send("c")
    terminal.expect("Carta · Compose · one", COMPOSE_BODY, after=opened)
    if EDITOR_MARKER.encode() in terminal.output[opened:]:
        raise AssertionError("Reopening the retained draft relaunched the editor")
    start = len(terminal.output)
    terminal.send("y")
    terminal.expect("Type yes to send", after=start)
    start = len(terminal.output)
    terminal.send("yes\r")
    terminal.expect("submission outcome is unknown", after=start)
    if (work / "send-calls").read_text().splitlines() != ["one"]:
        raise AssertionError("Retrying an uncertain send reran the transport")
    if recovery.read_bytes() != (work / "submitted.eml").read_bytes():
        raise AssertionError("Failed submission did not retain its recovery bytes")
    if (work / "mail" / "one" / "Sent").exists():
        raise AssertionError("Uncertain submission filed a successful Sent copy")
    if LEAVE_SCREEN in terminal.output[started:] or ENTER_SCREEN in terminal.output[started:]:
        raise AssertionError("Failed background send handed off the terminal")

    start = len(terminal.output)
    terminal.send("d")
    terminal.expect("Type discard to close the draft editor", after=start)
    start = len(terminal.output)
    terminal.send("discard\r")
    terminal.expect("Carta · Inbox · 2 threads", after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_send_reindex_failure(terminal, work, log):
    started, recovery = begin_gated_send(terminal, work)
    start = len(terminal.output)
    terminal.resize(180, 26)
    terminal.expect("Carta · Compose · one", "Sending message…", after=start)
    start = len(terminal.output)
    (work / "release-send").touch()
    terminal.expect(
        "Message sent but reindexing failed", REINDEX_FAILURE,
        "Carta · Inbox · 2 threads", after=start,
    )
    if recovery.exists():
        raise AssertionError("A sent message left recovery after only reindexing failed")
    if sum("new" in call for call in notmuch_calls(log)) != 1:
        raise AssertionError("The failing reindex was not attempted exactly once")
    if LEAVE_SCREEN in terminal.output[started:] or ENTER_SCREEN in terminal.output[started:]:
        raise AssertionError("Reindex failure handed off the terminal")

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_send_filing_retry(terminal, work, log):
    sent_folder = work / "mail" / "one" / "Sent"
    create_maildir(sent_folder)
    started, recovery = begin_gated_send(terminal, work)
    current = sent_folder / "cur"
    held = work / "sent-cur-original"
    outside = work / "sent-cur-outside-mail"
    outside.mkdir()
    current.rename(held)
    current.symlink_to(outside, target_is_directory=True)
    try:
        start = len(terminal.output)
        (work / "release-send").touch()
        terminal.expect("message accepted. Sent filing can be retried", after=start)
        if list(outside.iterdir()) or list((sent_folder / "new").iterdir()):
            raise AssertionError("Failed Sent filing wrote through the substituted directory")
        if recovery.read_bytes() != (work / "submitted.eml").read_bytes():
            raise AssertionError("Accepted submission lost recovery before local filing")
        if (work / "send-calls").read_text().splitlines() != ["one"]:
            raise AssertionError("Expected one accepted transport before retrying local filing")
        if any("new" in call for call in notmuch_calls(log)):
            raise AssertionError("Carta reindexed before successful Sent filing")
    finally:
        current.unlink()
        held.replace(current)

    start = len(terminal.output)
    terminal.send("y")
    terminal.expect("Type yes to send", after=start)
    start = len(terminal.output)
    terminal.send("yes\r")
    terminal.expect("Message sent", "Carta · Inbox · 2 threads", after=start)
    if recovery.exists():
        raise AssertionError("Successful local filing retry left a recovery file")
    if LEAVE_SCREEN in terminal.output[started:] or ENTER_SCREEN in terminal.output[started:]:
        raise AssertionError("Local filing retry handed off the terminal")

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def confirm_send(terminal, work, listing):
    start = len(terminal.output)
    terminal.send("y")
    terminal.expect("Type yes to send", after=start)
    if (work / "send-calls").exists():
        raise AssertionError("Carta sent before confirmation")
    start = len(terminal.output)
    terminal.send("yes\r")
    terminal.expect("Message sent", listing, after=start)


def verify_outbound_part(message):
    if message.get_content_type() != "multipart/mixed":
        raise AssertionError("Expected multipart/mixed for a message with an attachment")
    attachments = list(message.iter_attachments())
    if (
        len(attachments) != 1
        or attachments[0].get_filename() != OUTBOUND_ATTACHMENT_NAME
        or attachments[0].get_payload(decode=True) != ATTACHMENT_BYTES
    ):
        raise AssertionError("MIME attachment filename or binary content changed")


def exercise_outbound_attachment(terminal, open_key, attach_key, work, manager_key="v"):
    inbox = "Carta · Inbox · 2 threads"
    compose = "Carta · Compose · one"
    manager = "Carta · Draft attachments"
    with (work / "editor.py").open("a", encoding="utf-8") as editor:
        editor.write(
            'with draft.open("a", encoding="utf-8") as output:\n'
            '    output.write("A synthetic draft body row below the first screen.\\n" * 16384)\n'
        )

    def press(keys, *visible):
        start = len(terminal.output)
        terminal.send(keys)
        terminal.expect(*visible, after=start)

    def attach(name, contents, *visible):
        (work / name).write_bytes(contents)
        press(attach_key, "Attach file")
        press(f"{name}\r", *visible)

    terminal.expect(ENTER_SCREEN, inbox)
    start = len(terminal.output)
    terminal.send("c")
    expect_editor_return(terminal, start)

    directory = work / "outbound-directory"
    directory.mkdir()
    start = len(terminal.output)
    terminal.send(attach_key)
    terminal.expect("Attach file", after=start)
    start = len(terminal.output)
    terminal.send(f"{directory.name}\r")
    terminal.expect("attachment must be a regular file", after=start)

    keyboard_removal = "remove with keyboard.bin"
    mouse_removal = "remove with mouse.bin"
    keep_row = f"Attachment 1: {OUTBOUND_ATTACHMENT_NAME}"
    attach(OUTBOUND_ATTACHMENT_NAME, ATTACHMENT_BYTES, "Attachments: 1")
    attach(keyboard_removal, b"keyboard selection", "Attachments: 2")
    press(manager_key, manager, keep_row, f"Attachment 2: {keyboard_removal}")
    attach(mouse_removal, b"mouse selection", f"Attachment 3: {mouse_removal}")
    press("jx", f"Removed attachment {keyboard_removal}", f"Attachment 2: {mouse_removal}")
    press("q", compose, COMPOSE_BODY, "Attachments: 2")

    press(manager_key, manager, keep_row, f"Attachment 2: {mouse_removal}")
    terminal.send("\x1b[<0;8;3M\x1b[<0;8;3m")
    press("x", f"Removed attachment {mouse_removal}")
    press("q", compose, COMPOSE_BODY, "Attachments: 1")

    start = len(terminal.output)
    terminal.send("p")
    terminal.expect("Draft saved", inbox, after=start)
    draft_folder = work / "mail" / "one" / "Drafts"
    drafts = [*draft_folder.glob("new/*"), *draft_folder.glob("cur/*")]
    if len(drafts) != 1:
        raise AssertionError(f"Expected a single persisted draft, found {len(drafts)}")
    draft = drafts[0]
    saved_bytes = draft.read_bytes()
    parser = BytesParser(policy=policy.default)
    saved_message = parser.parsebytes(saved_bytes)
    verify_outbound_part(saved_message)
    if saved_message.get_all("X-Carta-Attachment-Count") != ["1"]:
        raise AssertionError("Persisted draft did not declare exactly one attachment")
    corrupt_bytes = saved_bytes.replace(
        b"X-Carta-Attachment-Count: 1", b"X-Carta-Attachment-Count: 2", 1,
    )
    if parser.parsebytes(corrupt_bytes).get_all("X-Carta-Attachment-Count") != ["2"]:
        raise AssertionError("Could not corrupt the expected count in the saved fixture")
    (work / OUTBOUND_ATTACHMENT_NAME).unlink()

    start = len(terminal.output)
    terminal.send("gd")
    terminal.expect("Carta · Drafts · 1 threads", COMPOSE_SUBJECT, after=start)
    editor_calls = work / "editor-calls"
    draft.write_bytes(corrupt_bytes)
    try:
        start = len(terminal.output)
        terminal.send(open_key)
        terminal.expect("saved draft declares 2 attachments but contains 1", after=start)
        if (
            editor_calls.read_text().splitlines() != ["edited"]
            or LEAVE_SCREEN in terminal.output[start:]
            or "Carta · Compose".encode() in terminal.output[start:]
        ):
            raise AssertionError("A draft with a mismatched count left Drafts for the editor")
    finally:
        draft.write_bytes(saved_bytes)

    start = len(terminal.output)
    terminal.send(open_key)
    expect_editor_return(terminal, start)
    terminal.expect("Attachments: 1", after=start)
    if editor_calls.read_text().splitlines() != ["edited", "edited"]:
        raise AssertionError("Expected exactly one editor launch for Compose and one for Drafts")

    confirm_send(terminal, work, "Carta · Drafts · 0 threads")
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def verify_neomutt_mime(raw, edit, *, sent=False, filed=False):
    message = BytesParser(policy=policy.default).parsebytes(raw)
    plain = message.get_body(preferencelist=("plain",))
    if (
        message.get_content_type() != "multipart/mixed"
        or str(message["Subject"]) != NEOMUTT_SUBJECT
        or str(message["In-Reply-To"]) != NEOMUTT_PARENT
        or str(message["References"]) != NEOMUTT_REFERENCES
        or plain is None
        or NEOMUTT_BODY not in plain.get_content()
        or edit not in plain.get_content()
    ):
        raise AssertionError("NeoMutt draft lost decoded body, edits, or reply headers")
    expected = {
        NEOMUTT_TEXT_NAME: ("text/plain", "iso-8859-1", NEOMUTT_TEXT_BYTES),
        NEOMUTT_BIN_NAME: ("application/octet-stream", None, ATTACHMENT_BYTES),
    }
    parts = list(message.iter_attachments())
    observed = {
        part.get_filename(): (
            part.get_content_type(), part.get_content_charset(), part.get_payload(decode=True),
        )
        for part in parts
    }
    if len(parts) != len(expected) or observed != expected:
        raise AssertionError(f"NeoMutt attachment names, content types, or bytes changed: {observed!r}")
    if filed:
        if message["Bcc"] is not None or PRIVATE_ADDRESS.encode() in raw:
            raise AssertionError("Filed NeoMutt message exposed its private Bcc")
    elif str(message["Bcc"]) != PRIVATE_ADDRESS:
        raise AssertionError("NeoMutt draft lost its private recipient")
    if sent and any(name.lower().startswith(("mutt-", "x-mutt-")) for name in message.keys()):
        raise AssertionError("Submission leaked private NeoMutt headers")


def expect_draft_attachments(terminal, manager_key, *names):
    start = len(terminal.output)
    terminal.send(manager_key)
    terminal.expect("Carta · Draft attachments", *names, after=start)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Compose", after=start)


def exercise_neomutt_drafts(terminal, open_key, work, source, manager_key="v"):
    terminal.expect(ENTER_SCREEN, "Inbox")
    listed = "Carta · Drafts · 1 threads"
    start = len(terminal.output)
    terminal.send("gd")
    terminal.expect(listed, after=start)
    start = len(terminal.output)
    terminal.send(open_key)
    expect_editor_return(terminal, start, subject=NEOMUTT_SUBJECT, body=NEOMUTT_POSTPONE)
    expect_draft_attachments(terminal, manager_key, NEOMUTT_TEXT_NAME, NEOMUTT_BIN_NAME)

    start = len(terminal.output)
    terminal.send("p")
    terminal.expect("Draft saved", listed, after=start)
    draft_folder = source.parent.parent
    all_drafts = [*draft_folder.glob("new/*"), *draft_folder.glob("cur/*")]
    if all_drafts != [source]:
        raise AssertionError(f"Postponing did not replace exactly the pinned source: {all_drafts!r}")
    saved = source.read_bytes()
    verify_neomutt_mime(saved, NEOMUTT_POSTPONE)

    start = len(terminal.output)
    terminal.send(open_key)
    expect_editor_return(terminal, start, subject=NEOMUTT_SUBJECT, body=NEOMUTT_SEND)
    expect_draft_attachments(terminal, manager_key, NEOMUTT_TEXT_NAME, NEOMUTT_BIN_NAME)
    if (work / "editor-calls").read_text().splitlines() != ["edited", "edited"]:
        raise AssertionError("Expected exactly one editor call per draft opening")

    held = work / "saved-neomutt-source"
    source.rename(held)
    source.write_bytes(saved)
    try:
        start = len(terminal.output)
        terminal.send("y")
        terminal.expect("Type yes to send", after=start)
        start = len(terminal.output)
        terminal.send("yes\r")
        terminal.expect("selected Maildir file was replaced", after=start)
        if (work / "send-calls").exists() or source.read_bytes() != saved:
            raise AssertionError("Carta submitted or removed the replacement draft file")
    finally:
        held.replace(source)

    confirm_send(terminal, work, "Carta · Drafts · 0 threads")
    if source.exists() or list(draft_folder.glob("cur/*")) or list(draft_folder.glob("new/*")):
        raise AssertionError("Successful NeoMutt send failed to remove the pinned draft")
    if (work / "send-calls").read_text().splitlines() != ["one"]:
        raise AssertionError("Expected exactly one fake submission from the selected account")
    verify_neomutt_mime((work / "submitted.eml").read_bytes(), NEOMUTT_SEND, sent=True)
    sent_folder = work / "mail" / "one" / "Sent"
    copies = [*sent_folder.glob("new/*"), *sent_folder.glob("cur/*")]
    if len(copies) != 1:
        raise AssertionError("Expected exactly one NeoMutt Sent copy")
    verify_neomutt_mime(copies[0].read_bytes(), NEOMUTT_SEND, sent=True, filed=True)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def verify_sent(work, *, outbound=False):
    calls = (work / "send-calls").read_text().splitlines()
    if calls != ["one"]:
        raise AssertionError(f"Expected exactly one submission using account one, got {calls!r}")
    sent_path = work / "mail" / "one" / "Sent"
    copies = [*sent_path.glob("new/*"), *sent_path.glob("cur/*")]
    if len(copies) != 1:
        raise AssertionError(f"Expected one Sent copy, found {len(copies)}")
    if stat.S_IMODE(copies[0].stat().st_mode) != 0o600:
        raise AssertionError("Sent message permissions are not private")
    if (work / "mail" / "two" / "Sent").exists():
        raise AssertionError("Carta filed the message under the wrong account")

    parser = BytesParser(policy=policy.default)
    submitted = parser.parsebytes((work / "submitted.eml").read_bytes())
    filed = parser.parsebytes(copies[0].read_bytes())
    if str(submitted["Bcc"]) != PRIVATE_ADDRESS or filed["Bcc"] is not None:
        raise AssertionError("Bcc must be present for submission and absent from Sent")
    if PRIVATE_ADDRESS.encode() in copies[0].read_bytes():
        raise AssertionError("Private recipient unexpectedly appeared in Sent bytes")
    for message in [submitted, filed]:
        body = message.get_body(preferencelist=("plain",))
        if (
            str(message["From"]) != "one@example.test"
            or str(message["To"]) != "fixture-recipient@example.test"
            or str(message["Subject"]) != COMPOSE_SUBJECT
            or body is None
            or COMPOSE_BODY not in body.get_content()
        ):
            raise AssertionError("Message did not preserve the selected account or edited content")
        if outbound:
            verify_outbound_part(message)


def smoke(binary, work, profile, env, scenario, *, writable):
    arguments = [str(binary), "--config", str(profile)]
    if not writable:
        original = profile.read_text(encoding="utf-8")
        profile.write_text("read_only = true\n" + original, encoding="utf-8")
    pid, master = pty.fork()
    if pid == 0:
        try:
            os.chdir(work)
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
            os.execve(binary, arguments, env)
        except OSError as error:
            os.write(2, f"Starting Carta: {error}\n".encode())
            os._exit(1)

    reaped = False
    try:
        scenario(Terminal(master))
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            ended, status = os.waitpid(pid, os.WNOHANG)
            if ended:
                reaped = True
                code = os.waitstatus_to_exitcode(status)
                if code != 0:
                    raise AssertionError(f"Carta exited with status {code}")
                return
            time.sleep(0.02)
        raise AssertionError("Carta did not exit after leaving fullscreen")
    finally:
        if not reaped:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)
        os.close(master)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the cargo-built Carta binary")
    parser.add_argument("--open-key", default="o", help="generated key binding for Open")
    parser.add_argument("--attach-key", default="a", help="generated key binding for AttachFile")
    parser.add_argument(
        "--attachment-manager-key", default="v", help="generated key for the attachment manager",
    )
    parser.add_argument(
        "--exercise-writes", action="store_true",
        help="also check read, archive staging, and unread actions on a fresh fixture",
    )
    parser.add_argument(
        "--exercise-compose", action="store_true",
        help="also check editor handoff, sender identity, confirmation, and private Sent filing",
    )
    parser.add_argument(
        "--exercise-archive", action="store_true",
        help="also check background archives, move hook ordering, and failure recovery",
    )
    parser.add_argument(
        "--exercise-move-safety", action="store_true",
        help="also check cross-account duplicate, replaced-file, and symlink move guards",
    )
    parser.add_argument(
        "--exercise-navigation", action="store_true",
        help="also check the Links screen and discovery and filtering of physical mailboxes",
    )
    parser.add_argument(
        "--exercise-drafts", action="store_true",
        help="also check persisted drafts open in the pager read-only and the editor when writable",
    )
    parser.add_argument(
        "--exercise-outbound-attachment", action="store_true",
        help="also check path errors and binary attachments across postponing, resuming, and sending",
    )
    parser.add_argument(
        "--exercise-sync", action="store_true",
        help="also check Ctrl-R runs the configured fake sync and reindexes its delivery",
    )
    parser.add_argument(
        "--exercise-refresh", action="store_true",
        help="also check timed read-only refresh updates the index without running notmuch new",
    )
    parser.add_argument(
        "--exercise-reader-ui", action="store_true",
        help="also check generated thread columns, physical mouse input, and reader layout cycling",
    )
    parser.add_argument(
        "--exercise-responsive-load", action="store_true",
        help="also check replacing and cancelling a deliberately slow fixture mailbox query",
    )
    parser.add_argument(
        "--exercise-background-read-mark", action="store_true",
        help="also check the pager and queued tags while Notmuch delays the read-state write",
    )
    parser.add_argument(
        "--exercise-streaming-mailbox", action="store_true",
        help="also check that early Notmuch search rows render before the full JSON array arrives",
    )
    parser.add_argument(
        "--exercise-neomutt-drafts", action="store_true",
        help="also check opening, postponing, and submitting a NeoMutt multipart draft",
    )
    parser.add_argument(
        "--exercise-responsive-reader", action="store_true",
        help="also check responsive reader navigation while Notmuch holds a selected body",
    )
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="carta-smoke-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work)
        smoke(
            binary, work, profile, env,
            lambda terminal: exercise(terminal, args.open_key, work, env, False),
            writable=False,
        )
        expect_count(env, "tag:unread", 3)
    if args.exercise_writes:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-write-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, archive=True)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise(terminal, args.open_key, work, env, True),
                writable=True,
            )
            expect_count(env, "id:second@example.test AND tag:unread", 1)
            expect_count(env, f"tag:{scoped_move_tag('two/Inbox', 'to-archive')}", 1)
            expect_count(env, "tag:to-archive", 0)
    if args.exercise_compose:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-compose-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, compose=True)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_compose(terminal, work),
                writable=True,
            )
            verify_sent(work)
        with tempfile.TemporaryDirectory(prefix="carta-smoke-display-name-") as directory:
            work = Path(directory)
            profile, env = create_display_name_fixture(work)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_account_display_name(terminal, work),
                writable=True,
            )
        for mode in ("success", "fail", "reindex-failure", "filing-retry"):
            with tempfile.TemporaryDirectory(prefix=f"carta-smoke-send-{mode}-") as directory:
                work = Path(directory)
                profile, env = create_fixture(
                    work, compose=True, archive=True, sync="healthy", send_mode=mode,
                )
                launch_env, log = watch_notmuch(work, env, fail_reindex=mode == "reindex-failure")
                if mode == "success":
                    scenario = lambda terminal: exercise_background_send(
                        terminal, args.open_key, work, env, log,
                    )
                elif mode == "fail":
                    scenario = lambda terminal: exercise_background_send_failure(terminal, work)
                elif mode == "reindex-failure":
                    scenario = lambda terminal: exercise_send_reindex_failure(terminal, work, log)
                else:
                    scenario = lambda terminal: exercise_send_filing_retry(terminal, work, log)
                smoke(binary, work, profile, launch_env, scenario, writable=True)
                if mode != "fail":
                    verify_sent(work)
    if args.exercise_archive:
        for mode in (None, "gated", "fail"):
            with tempfile.TemporaryDirectory(prefix="carta-smoke-archive-") as directory:
                work = Path(directory)
                profile, env = create_fixture(work, archive=True, move_mode=mode)
                smoke(
                    binary, work, profile, env,
                    lambda terminal: exercise_archive(terminal, args.open_key, work, env, mode=mode),
                    writable=True,
                )
    if args.exercise_move_safety:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-move-safety-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, archive=True, duplicate=True, projects=True, trash=True)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_move_safety(terminal, args.open_key, work, env),
                writable=True,
            )
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_scoped_archive_after_restart(terminal, work, env),
                writable=True,
            )
    if args.exercise_navigation:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-navigation-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, projects=True)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_navigation(terminal, args.open_key, work, env),
                writable=False,
            )
    if args.exercise_drafts:
        for writable in (False, True):
            with tempfile.TemporaryDirectory(prefix="carta-smoke-drafts-") as directory:
                work = Path(directory)
                profile, env = create_fixture(work, drafts=True)
                draft = work / "mail" / "one" / "Drafts" / "cur" / "persisted:2,DS"
                original = draft.read_bytes()
                smoke(
                    binary, work, profile, env,
                    lambda terminal: exercise_drafts(terminal, args.open_key, writable),
                    writable=writable,
                )
                if draft.read_bytes() != original:
                    raise AssertionError("Opening a draft modified the persisted message")
    if args.exercise_outbound_attachment:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-outbound-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, compose=True, outbound=True)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_outbound_attachment(
                    terminal, args.open_key, args.attach_key, work, args.attachment_manager_key,
                ),
                writable=True,
            )
            verify_sent(work, outbound=True)
    if args.exercise_sync:
        for mode in ("healthy", "gated", "hook-failure", "reindex-failure"):
            with tempfile.TemporaryDirectory(prefix=f"carta-smoke-sync-{mode}-") as directory:
                work = Path(directory)
                profile, env = create_fixture(work, archive=mode == "gated", sync=mode)
                fail_reindex = mode == "reindex-failure"
                launch_env, log = watch_notmuch(work, env, fail_reindex=fail_reindex)
                launch_env["NOTMUCH_CONFIG"] = str(work / "unused-notmuch.ini")
                if mode == "gated":
                    scenario = lambda terminal: exercise_gated_sync(terminal, args.open_key, work, env, log)
                elif mode == "healthy":
                    scenario = lambda terminal: exercise_sync(terminal, work, env, log)
                else:
                    scenario = lambda terminal: exercise_failed_sync(
                        terminal, work, env, log, fail_reindex=fail_reindex,
                    )
                smoke(binary, work, profile, launch_env, scenario, writable=True)
    if args.exercise_refresh:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-refresh-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work)
            profile.write_text(
                "refresh_seconds = 1\n" + profile.read_text(encoding="utf-8"), encoding="utf-8",
            )
            launch_env, log = watch_notmuch(work, env)
            smoke(
                binary, work, profile, launch_env,
                lambda terminal: exercise_refresh(terminal, args.open_key, work, env, log),
                writable=False,
            )
    if args.exercise_reader_ui:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-reader-ui-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, reader=True)
            smoke(binary, work, profile, env, exercise_reader_ui, writable=False)
    if args.exercise_responsive_load:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-responsive-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work)
            thread_id, = notmuch_json(env, "threads", "id:first@example.test")
            slow_thread = f"thread:{thread_id}"
            decoy_id, = notmuch_json(env, "threads", "id:decoy@example.test")
            decoy_thread = f"thread:{decoy_id}"
            launch_env, log = watch_notmuch(
                work, env, delay_query='folder:"two/Inbox"', delay_show=slow_thread,
            )
            smoke(
                binary, work, profile, launch_env,
                lambda terminal: exercise_responsive_load(
                    terminal, env, log, args.open_key, slow_thread, decoy_thread,
                ),
                writable=True,
            )
    if args.exercise_background_read_mark:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-read-mark-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, archive=True)
            launch_env, log = watch_notmuch(work, env, hold_tag='id:"first@example.test"')
            smoke(
                binary, work, profile, launch_env,
                lambda terminal: exercise_background_read_mark(terminal, args.open_key, work, env, log),
                writable=True,
            )
    if args.exercise_streaming_mailbox:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-stream-") as directory:
            work = Path(directory)
            profile, env = create_stream_fixture(work)
            launch_env, _ = watch_notmuch(work, env, stream_query='folder:"two/Inbox"')
            smoke(
                binary, work, profile, launch_env,
                lambda terminal: exercise_streaming_mailbox(terminal, args.open_key, work),
                writable=False,
            )
    if args.exercise_neomutt_drafts:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-neomutt-") as directory:
            work = Path(directory)
            profile, env, source = create_neomutt_fixture(work)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_neomutt_drafts(
                    terminal, args.open_key, work, source, args.attachment_manager_key,
                ),
                writable=True,
            )
    if args.exercise_responsive_reader:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-reader-load-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, archive=True)
            launch_env, log = watch_notmuch(work, env, hold_body='id:"second@example.test"')
            smoke(
                binary, work, profile, launch_env,
                lambda terminal: exercise_responsive_reader(terminal, args.open_key, work, env, log),
                writable=True,
            )
        with tempfile.TemporaryDirectory(prefix="carta-smoke-removed-reader-copy-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, duplicate=True)
            write_message(
                work / "mail" / "two" / "Inbox", "later-physical", "two@example.test",
                f"Re: {THREAD_SUBJECT}", 4, "Later physical Inbox reply", parent="first",
            )
            subprocess.run(["notmuch", "new", "--no-hooks"], env=env, cwd=work, check=True, capture_output=True, timeout=5)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_removed_reader_copy(terminal, args.open_key, work, env),
                writable=True,
            )
    print("Carta PTY smoke test passed")


if __name__ == "__main__":
    main()
