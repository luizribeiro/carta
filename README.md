# Carta

Carta is an iocraft mail client for a Notmuch index and local Maildir. It can use
an existing sync command, sendmail-compatible transport, and attachment/browser
helpers.

Carta opens the thread list and reader in Rex panes when launched inside Rex.
In a regular terminal, umux arranges both panes in the same terminal. The adaptive
reader moves to the right at 160 workspace columns and below the list at smaller
sizes. In the embedded host, F6 and Shift+F6 switch panes.

The configured draft editor uses a dedicated terminal window in Rex. In an
ordinary terminal, Carta releases the terminal while the editor runs and restores
the workspace when it exits.

## Development

```sh
nix develop
cargo build --locked
cargo test --locked --workspace --features carta-codegen/emit
python3 tests/terminal_smoke.py target/debug/carta \
  --exercise-writes --exercise-compose --exercise-archive --exercise-move-safety \
  --exercise-navigation --exercise-drafts --exercise-outbound-attachment \
  --exercise-sync --exercise-refresh --exercise-reader-ui \
  --exercise-responsive-load --exercise-background-read-mark \
  --exercise-streaming-mailbox --exercise-neomutt-drafts --exercise-responsive-reader
python3 -B tests/reader_preview_smoke.py target/debug/carta
python3 -B tests/message_navigation_smoke.py target/debug/carta
python3 -B tests/long_pager_smoke.py target/debug/carta
python3 -B tests/message_lists_smoke.py target/debug/carta
python3 -B tests/raw_browser_smoke.py target/debug/carta
python3 -B tests/calendar_preview_smoke.py target/debug/carta
python3 -B tests/attachment_io_smoke.py target/debug/carta
python3 -B tests/filing_smoke.py target/debug/carta
python3 -B tests/index_refresh_smoke.py target/debug/carta
python3 -B tests/triage_smoke.py target/debug/carta
python3 -B tests/queue_views_smoke.py target/debug/carta
python3 -B tests/postpone_smoke.py target/debug/carta
python3 -B tests/compose_prepare_smoke.py target/debug/carta
python3 -B tests/draft_preview_smoke.py target/debug/carta
python3 -B tests/rex_smoke.py target/debug/carta
```

The terminal tests use disposable Maildirs. The Rex smoke starts its own local
server. The Rust backend tests use the Notmuch executable from the development
shell.

Edit [carta_spec.rs](carta_spec.rs) to change a screen, mailbox view, binding,
reader layout, metadata column, or workflow rule. The spec selects the Drafts
reader or editor, controls sender selection, and declares compose prompts and
their success paths. Cargo runs [the generator](codegen/src/emit.rs) and owns the
generated module in `OUT_DIR`. The same declarations drive dispatch, context help, and
confirmation text. To inspect the emitted Rust after a debug build, look for
`target/debug/build/carta-*/out/carta.rs`. Local accounts and commands are
runtime settings.

## Read-only trial

On a machine with the two Maildirs and the existing Notmuch configuration,
run this from a clone.

```sh
nix develop -c cargo run --locked -- --config examples/neomutt-reader.toml
```

The reader profile uses `~/mail`, includes the account folders from the NeoMutt
setup, and enables read-only mode. Confirm that `notmuch count '*'` finds mail on
the machine before starting. `--check-config` checks the profile without opening
the database. The index refreshes from Notmuch every 90 seconds by default and
keeps the selected thread. Set `refresh_seconds` in the profile to a different
interval, or set it to zero to disable refresh. The timer reads the existing
index, so mail delivered by a separate process appears after that process
updates Notmuch.

## Configure a different mailbox

Copy [the example profile](examples/config.toml) to a local file and fill in the
absolute Notmuch config and Maildir root, the folders relative to that root,
and the transport for each account. Use `display_name` to give an account an
editable sender name in new messages, replies, and forwards. Command arrays take
an executable and its individual arguments. Use `~/` in the executable path for
a helper installed in your home directory. Keep credentials in the tools' own
configuration.
Set the sync command to a noninteractive executable such as your existing
`mailsync` wrapper. The sample uses `mbsync -a` with an existing mbsync
configuration. The command should finish its Maildir updates before it exits.
Carta reindexes after a successful exit. Include any local classification hooks
your setup relies on in that executable.

```sh
nix develop
cargo run --locked -- --config /path/to/carta.toml --read-only
```

Press `?` in any screen for commands. In the index, `j` and `k` select a thread,
`o` opens it, `/` limits the current view with a Notmuch query, and `gf` opens the
mailbox picker after searching for folders in the background. Use `/` in the
picker to filter configured and discovered Maildirs. The reader opens below the
index on narrower terminals and beside it on wider terminals. Press `P` to cycle
through adaptive, right, bottom, and full-screen layouts. Click a thread to open
it and use the wheel over either pane to scroll it. `b` toggles the mailbox
sidebar. The index shows relative dates and thread counts. Large folders show
their first rows while Notmuch is still searching. A `+` after the thread count
means more results may follow. The reader keeps the message headers visible
while you scroll. Escape cancels an active folder or message read.

In the index or pager, `L` finds links in the background. In the pager, `n` and
`p` move within the thread, the backtick toggles full-screen raw source, and `q`
returns to the index. `O` opens the message with your configured browser command.
In the pager, `o` uses `open_command` when configured and `browser_command`
otherwise. Both commands receive the raw MIME message on standard input,
including the original transfer encodings. Carta loads the source in the
background, and Escape cancels the load.

`--query` opens a one-off Notmuch query. Carta reads
`$XDG_CONFIG_HOME/carta/config.toml` by default, with `~/.config/carta/config.toml`
as the fallback.

With the split reader open, `j` and `k` open the next or previous thread in the
index. Use the arrow keys, `Ctrl-d` or `Ctrl-u`, or Page Down and Page Up to
scroll the message. In full-screen mode, `j` and `k` also scroll the body.
The selection changes immediately and the reader shows headers as soon as they
arrive. Keep pressing `j` or `k` to skip past a thread while its message is
loading. You can use `n` and `p` once the thread headers arrive. Escape returns to
the previous loaded message or the index if you just opened the reader.
Use End or `G` to jump to the bottom. Carta wraps long messages in the
background and keeps the bottom in view when you resize after jumping there.

Press `v` in the reader to load the attachment list in the background. Open a
calendar attachment with Enter to view the event, time zone, organizer, and
description in Carta. In the attachment list, `s` saves the original file and
`O` prepares it in the background before opening it in your system viewer.
You can press Escape while the viewer is being prepared. Attachment and message
source saves continue in the background after you choose a destination.

With writes enabled, `e`, `#`, and `!` stage archive, trash, and spam review.
These tag updates and `U` for unread run in the background. You can keep
browsing and press `A` while earlier marks are still being written.
After adding an archive, trash, or spam review mark to the current selection,
Carta advances to the next thread in the index or the next message in the
reader. At the end of a thread, the reader opens the next thread if available.
Archive and trash marks name a physical Inbox. If a message appears in two
account inboxes, open the intended account Inbox to stage its copy. `A` applies
explicit moves first and then runs the configured automatic move command in the
background. Carta reports the result in the status line and returns to Inbox if
you stay idle or refreshes the mailbox you continued using.
`Ctrl-R` runs sync in the background. You can keep reading while sync runs, and
mail writes are available again after reindexing. Carta returns to Inbox after
an idle sync or refreshes the view you continued using. `$` runs just the
Notmuch reindex in the background and refreshes the view you are reading.
Use `l` to choose a folder for the selected copy. Press Enter to move it in the
background. You can return to reading while Carta moves the files and reindexes.
Carta reads legacy archive and trash tags when only one account Inbox contains
the message.

Press `gm` to inspect Pending moves and `g!` to open Spam review. Opening mail
in either queue preserves its unread state. In Spam review, `!` clears the
review flag. `A` applies pending moves from any mailbox.

`c` opens the external editor for a new message. In Compose, use `a` to attach
a file, `x` to remove an attachment by number, `p` to postpone, and `y` to confirm
sending. Press `v` to see the draft attachments. Use `j`, `k`, the arrow keys,
or a mouse click to select an attachment, then press `x` to remove it. Press `q`
to return to the draft. Press `o` or Enter in the list to open the selected
attachment's stored copy in your system viewer.
Carta reads files you attach in the background. Press Escape to cancel the
attachment load.
After confirmation, delivery and Sent indexing run in the background. Press `q`
from Compose to keep reading. Mail writes resume once delivery finishes, and
Carta reports the result in the status line.
Postponing saves the draft with its attachments and indexes it in the background.
Press `q` to return to reading while the save runs. If saving fails before the
file is written, Carta keeps the draft available to retry.
Reply and forward use the physical account when it can be identified from the
selected message. Open a physical account mailbox to choose the sender when a
message has multiple copies.

Carta prepares replies, forwards, and saved drafts in the background before
opening the editor. Press Escape to cancel preparation and stay in the reader
or index. During editor staging, Escape keeps the draft in Compose. Use `e` to retry.

Carta opens existing NeoMutt plain-text drafts and ordinary multipart drafts
with attachments in the editor. It decodes flowed text and retains attachment
bytes and types when you postpone again. Drafts with NeoMutt signing or
encryption settings need to be completed in NeoMutt.
