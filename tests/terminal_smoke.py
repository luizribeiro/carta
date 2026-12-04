#!/usr/bin/env python3
"""Smoke-test a built Carta binary with isolated Notmuch mail and a PTY."""

import argparse
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import shlex
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import termios
import time
from email import policy
from email.message import EmailMessage
from email.parser import BytesParser


THREAD_SUBJECT = "Carta fixture conversation"
FIRST_BODY = "First account fixture body"
SECOND_BODY = "Second account fixture body"
DECOY_SUBJECT = "Newer fixture thread"
ATTACHMENT_NAME = "sample.bin"
ATTACHMENT_BYTES = b"Carta\x00fixture\xff\r\n" + bytes(range(256))
COMPOSE_SUBJECT = "Fixture edited subject"
COMPOSE_BODY = "Fixture body edited outside Carta"
PRIVATE_ADDRESS = "private@example.test"
ENTER_SCREEN = b"\x1b[?1049h"
LEAVE_SCREEN = b"\x1b[?1049l"


def write_message(maildir, identifier, address, subject, day, body, parent=None, attachment=False):
    message = EmailMessage()
    message["Message-ID"] = f"<{identifier}@example.test>"
    message["From"] = "Fixture Sender <fixture@example.test>"
    message["To"] = address
    message["Subject"] = subject
    message["Date"] = f"{day} Jan 2025 12:00:00 +0000"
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


def create_fixture(work, *, compose=False, archive=False):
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
    commands = create_compose_commands(work) if compose else {}
    settings = []
    if compose:
        editor = shlex.join(commands["editor"])
        settings = [
            f"editor = {json.dumps(editor)}",
            f"move_command = {json.dumps(commands['move'])}",
        ]
    if archive:
        move = json.dumps(create_archive_hook(work))
        settings.append(f"move_command = {move}")
    account_tables = []
    for name, address in accounts.items():
        folder = f"{name}/Inbox"
        for subdir in ("cur", "new", "tmp"):
            (mail / folder / subdir).mkdir(parents=True)
        account = (
            f'[[accounts]]\nname = "{name}"\naddress = "{address}"\n'
            f'inbox = "{folder}"\n'
        )
        if compose:
            send = json.dumps([*commands["send"], name])
            account += f'send_command = {send}\nsent = "{name}/Sent"\n'
            account += f"copy_sent = {str(name == 'one').lower()}\n"
        else:
            account += 'send_command = ["false"]\n'
        if archive:
            account += f'archive = "{name}/Archive"\n'
        account_tables.append(account)
    profile.write_text(
        f"notmuch_config = {json.dumps(str(notmuch_config))}\n"
        f"mail_root = {json.dumps(str(mail))}\n"
        + "\n".join([*settings, "", *account_tables]),
        encoding="utf-8",
    )

    one, two = (mail / name / "Inbox" for name in accounts)
    write_message(one, "first", accounts["one"], THREAD_SUBJECT, 1, FIRST_BODY, attachment=True)
    write_message(
        two, "second", accounts["two"], f"Re: {THREAD_SUBJECT}", 2,
        SECOND_BODY, parent="first",
    )
    write_message(one, "decoy", accounts["one"], DECOY_SUBJECT, 3, "Separate fixture body")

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


def create_compose_commands(work):
    editor = work / "editor.py"
    message = (
        "From: one@example.test\n"
        "To: fixture-recipient@example.test\n"
        f"Bcc: {PRIVATE_ADDRESS}\nSubject: {COMPOSE_SUBJECT}\n\n{COMPOSE_BODY}\n"
    )
    editor.write_text(
        f"""import os
from pathlib import Path
import sys
import termios

assert all(os.isatty(fd) for fd in (0, 1, 2))
flags = termios.tcgetattr(0)[3]
assert flags & termios.ICANON and flags & termios.ECHO
draft = Path(sys.argv[1])
assert "From: one@example.test" in draft.read_text()
draft.write_text({message!r})
print("Fixture editor finished", flush=True)
""",
        encoding="utf-8",
    )
    send = work / "send.py"
    send.write_text(
        """from pathlib import Path
import sys

with Path("send-calls").open("a") as calls:
    calls.write(sys.argv[1] + "\\n")
Path("submitted.eml").write_bytes(sys.stdin.buffer.read())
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


def create_archive_hook(work):
    hook = work / "verify-archive.py"
    hook.write_text(
        """import json
from pathlib import Path
import subprocess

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
seen = {
    "first": [str(path.relative_to(root)) for path in first],
    "second": [str(path.relative_to(root)) for path in second],
    "originals": [str(path.relative_to(root)) for path in originals],
    "archive_exists": len(second) == 1 and second[0].is_file(),
}
report = Path("archive-hook.json")
with report.open("x") as record:
    json.dump(seen, record)
assert len(first) == 1 and first[0].parent.parent == root / "one" / "Inbox"
assert len(second) == 1 and second[0].parent.parent == root / "two" / "Archive"
assert not originals and seen["archive_exists"]
""",
        encoding="utf-8",
    )
    return [sys.executable, str(hook)]


class Terminal:
    def __init__(self, master):
        self.master = master
        self.output = bytearray()

    def send(self, keys):
        os.write(self.master, keys.encode())

    def expect(self, *needles, after=0):
        markers = [needle.encode() if isinstance(needle, str) else needle for needle in needles]
        deadline = time.monotonic() + 10
        while any(self.output.find(marker, after) < 0 for marker in markers):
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
        missing = [marker for marker in markers if self.output.find(marker, after) < 0]
        if missing:
            raise AssertionError(f"Missing {missing!r} in terminal output {self.output[after:][-3000:]!r}")


def expect_count(env, query, expected):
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
        time.sleep(0.05)


def open_thread(terminal, open_key):
    start = len(terminal.output)
    terminal.send(open_key)
    terminal.expect("Carta · Message", "Message 1/2", FIRST_BODY, after=start)


def return_to_index(terminal):
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect("Carta · Inbox · 2 threads", THREAD_SUBJECT, after=start)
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

    # With only Inbox configured, the three aggregate views precede the two account views.
    start = len(terminal.output)
    terminal.send("jjjj\r")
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
    if writable:
        expect_count(env, "id:first@example.test AND tag:unread", 0)
        expect_count(env, "id:second@example.test AND tag:unread", 1)

    start = len(terminal.output)
    terminal.send("`")
    terminal.expect("Message-ID: <first@example.test>", after=start)
    start = len(terminal.output)
    terminal.send("`")
    terminal.expect("Message 1/2", FIRST_BODY, after=start)
    exercise_attachment(terminal, work)

    start = len(terminal.output)
    terminal.send("n")
    terminal.expect("Message 2/2", SECOND_BODY, after=start)
    if writable:
        expect_count(env, "id:second@example.test AND tag:unread", 0)
        terminal.send("e")
        expect_count(env, "id:second@example.test AND tag:to-archive", 1)
        expect_count(env, "tag:to-archive", 1)
        terminal.send("U")
        expect_count(env, "id:second@example.test AND tag:unread", 1)
    return_to_index(terminal)

    if not writable:
        open_thread(terminal, open_key)
        return_to_index(terminal)
        exercise_physical_folder(terminal, open_key)
    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def exercise_archive(terminal, open_key, work, env):
    index = "Carta · Inbox · 2 threads"
    terminal.expect(ENTER_SCREEN, index, DECOY_SUBJECT, THREAD_SUBJECT)
    terminal.send("j")
    open_thread(terminal, open_key)
    start = len(terminal.output)
    terminal.send("n")
    terminal.expect("Message 2/2", SECOND_BODY, after=start)

    terminal.send("e")
    expect_count(env, "id:second@example.test AND tag:to-archive", 1)
    expect_count(env, 'id:second@example.test AND folder:"two/Inbox"', 1)
    report = work / "archive-hook.json"
    if report.exists():
        raise AssertionError("Staging archive ran the move hook")

    start = len(terminal.output)
    terminal.send("A")
    terminal.expect(LEAVE_SCREEN, ENTER_SCREEN, index, after=start)
    observed = json.loads(report.read_text())
    if (
        not observed["archive_exists"]
        or observed["originals"]
        or len(observed["second"]) != 1
        or not observed["second"][0].startswith("two/Archive/")
    ):
        raise AssertionError(f"Move hook observed archive before it was complete: {observed}")
    expect_count(env, 'id:second@example.test AND folder:"two/Archive"', 1)
    expect_count(env, 'id:second@example.test AND folder:"two/Inbox"', 0)
    expect_count(env, 'id:first@example.test AND folder:"one/Inbox"', 1)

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
    terminal.expect(
        LEAVE_SCREEN, "Fixture editor finished", ENTER_SCREEN,
        "Carta · Compose · one", COMPOSE_SUBJECT, COMPOSE_BODY,
        after=start,
    )
    editor_marker = b"Fixture editor finished"
    leave = terminal.output.index(LEAVE_SCREEN, start)
    edited = terminal.output.index(editor_marker, start)
    entered = terminal.output.index(ENTER_SCREEN, start)
    if not leave < edited < entered:
        raise AssertionError("The editor did not run between fullscreen sessions")

    start = len(terminal.output)
    terminal.send("y")
    terminal.expect("Type yes to send", after=start)
    if (work / "send-calls").exists():
        raise AssertionError("Carta sent before confirmation")
    start = len(terminal.output)
    terminal.send("yes\r")
    terminal.expect("Message sent", "Carta · Inbox · 2 threads", after=start)

    start = len(terminal.output)
    terminal.send("q")
    terminal.expect(LEAVE_SCREEN, after=start)


def verify_sent(work):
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
        if (
            str(message["From"]) != "one@example.test"
            or str(message["To"]) != "fixture-recipient@example.test"
            or str(message["Subject"]) != COMPOSE_SUBJECT
            or COMPOSE_BODY not in message.get_content()
        ):
            raise AssertionError("Message did not preserve the selected account or edited content")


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
    parser.add_argument(
        "--exercise-writes", action="store_true",
        help="also check read, archive staging, and unread actions on a fresh fixture",
    )
    parser.add_argument(
        "--exercise-compose", action="store_true",
        help="also check editor handoff, confirmation, and private Sent filing with a fake sender",
    )
    parser.add_argument(
        "--exercise-archive", action="store_true",
        help="also check staged archive moves are reindexed before the configured move hook",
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
            profile, env = create_fixture(work)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise(terminal, args.open_key, work, env, True),
                writable=True,
            )
            expect_count(env, "id:second@example.test AND tag:unread", 1)
            expect_count(env, "tag:to-archive", 1)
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
    if args.exercise_archive:
        with tempfile.TemporaryDirectory(prefix="carta-smoke-archive-") as directory:
            work = Path(directory)
            profile, env = create_fixture(work, archive=True)
            smoke(
                binary, work, profile, env,
                lambda terminal: exercise_archive(terminal, args.open_key, work, env),
                writable=True,
            )
    print("Carta PTY smoke test passed")


if __name__ == "__main__":
    main()
