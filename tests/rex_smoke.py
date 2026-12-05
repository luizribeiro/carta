#!/usr/bin/env python3
"""Exercise Carta's native panes on a private Rex server with fixture mail."""

import argparse
import json
import subprocess
import tempfile
import time
from pathlib import Path

from terminal_smoke import COMPOSE_BODY, FIRST_BODY, SECOND_BODY, THREAD_SUBJECT, create_fixture


def wait_for(description, read, matches=bool):
    deadline = time.monotonic() + 10
    while True:
        value = read()
        if matches(value):
            return value
        if time.monotonic() >= deadline:
            raise AssertionError(f"Timed out waiting for {description}: {value!r}")
        time.sleep(0.05)


def smoke(rex, binary, profile, work):
    query = f'subject:"{THREAD_SUBJECT}"'
    created = json.loads(rex(
        "new", "carta-smoke", "--cwd", work, "--shell=none", "--keep-open", "--json", "--",
        binary, "--config", profile, "--query", query,
    ))
    session = created["session_id"]
    threads = created["initial_windows"][0]["block_ids"][0]

    def windows():
        return json.loads(rex("api", "call", "-s", session, "session.view"))["windows"]

    def layout():
        return windows()[0]["layers"][0]["layout"]

    def capture(block, expected):
        wait_for(expected, lambda: rex("capture", "-b", block, "--trim"), lambda text: expected in text)

    def press(block, *keys):
        rex("send-key", "-b", block, *keys)

    def resize(block, columns, rows):
        rex("block", "call", "-b", block, "resize", json.dumps(dict(columns=columns, rows=rows)))

    def split(direction):
        branch = wait_for(
            f"{direction} native split",
            lambda: layout().get("split", {}),
            lambda branch: branch.get("direction") == direction,
        )
        assert branch["before"]["block_id"] == threads, branch
        return branch["after"]["block_id"]

    resize(threads, 159, 36)
    capture(threads, "1 threads")
    capture(threads, THREAD_SUBJECT)
    press(threads, "o")
    reader = split("vertical")
    resize(threads, 159, 20)
    resize(reader, 159, 20)
    capture(reader, FIRST_BODY)
    rex("block", "focus", "-s", session, reader)

    resize(threads, 160, 20)
    resize(reader, 160, 20)
    assert split("horizontal") == reader
    resize(threads, 80, 25)
    resize(reader, 80, 25)
    press(reader, "n")
    capture(reader, SECOND_BODY)
    resize(threads, 79, 25)
    resize(reader, 80, 25)
    assert split("vertical") == reader
    assert windows()[0]["focused_block_id"] == reader
    capture(reader, "Message 2/2")

    rex("block", "close", "-s", session, reader)
    wait_for("reader closing", lambda: layout().get("block_id") == threads)
    capture(threads, "Message 2/2")
    capture(threads, SECOND_BODY)
    press(threads, "q")
    capture(threads, "1 threads")

    press(threads, "o")
    reopened = split("vertical")
    assert reopened != reader
    capture(reopened, "Subject:")
    press(reopened, "q")
    wait_for("reopened reader closing", lambda: layout().get("block_id") == threads)
    capture(threads, "1 threads")

    def editor_block():
        return next((block["block_id"] for window in windows()
                     for layer in window["layers"] for block in layer["blocks"]
                     if block["label"] == "Carta Editor"), None)

    press(threads, "ctrl+q", "c")
    editor = wait_for("editor terminal", editor_block)
    capture(editor, "Fixture editor waiting")
    rex("send", "-b", editor, "fixture edit")
    press(editor, "enter")
    capture(threads, COMPOSE_BODY)
    assert editor_block() is None
    press(threads, "q", "q")
    capture(threads, "retained draft")
    press(threads, "c", "d")
    capture(threads, "Type discard")
    rex("send", "-b", threads, "\x1b[200~discard\x1b[201~")
    press(threads, "enter")
    capture(threads, "Editor session discarded")

    press(threads, "o")
    reader = split("vertical")
    capture(reader, "Subject:")
    rex("block", "close", "-s", session, threads)
    wait_for("thread pane closing", lambda: layout().get("block_id") == reader)
    press(reader, "q")
    threads = wait_for(
        "thread pane restored",
        lambda: layout().get("block_id"),
        lambda block: block is not None and block != reader,
    )
    capture(threads, "1 threads")

    press(threads, "q")
    wait_for(
        "Carta pane closing",
        lambda: threads not in rex("block", "ls", "--all", "--quiet", "--short=false").splitlines(),
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    binary = parser.parse_args().binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="carta-rex-") as directory:
        work = Path(directory)
        profile, env = create_fixture(work, compose=True)
        with (work / "editor.py").open("a", encoding="utf-8") as editor:
            editor.write('assert input("Fixture editor waiting: ") == "fixture edit"\n')
        socket = work / "rex.sock"
        endpoint = f"unix://{socket}"
        env = {key: value for key, value in env.items() if not key.startswith("REX_")}
        env["REX_SERVER"] = endpoint

        def rex(*args):
            return subprocess.check_output(
                ["rex", "--server", endpoint, "--autostart=false", *args],
                text=True, env=env, timeout=10,
            )

        with subprocess.Popen(
            ["rex", "server", "run", "--listen", endpoint, "--restore=false", "--log-level=warn",
             "--state-dir", work / "rex-state"], env=env,
        ) as server:
            try:
                wait_for("private Rex server", socket.exists)
                smoke(rex, binary, profile, work)
            finally:
                server.terminate()
    print("Carta Rex smoke test passed")


if __name__ == "__main__":
    main()
