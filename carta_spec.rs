use carta_codegen::{
    Action as A, Alternative, Binding, Condition, Content, Folder, Key, Mode, Screen, View,
};

const MAIL: &[Mode] = &[Mode::Index, Mode::Pager];
const INDEX: &[Mode] = &[Mode::Index];
const PAGER: &[Mode] = &[Mode::Pager];
const FILE_TO: &[Mode] = &[Mode::FileTo];
const ATTACHMENTS: &[Mode] = &[Mode::Attachments];
const LINKS: &[Mode] = &[Mode::Links];
const COMPOSE: &[Mode] = &[Mode::Compose];
const VIEWS_SCREEN: &[Mode] = &[Mode::Views];
const ALL: &[Mode] = &Mode::ALL;

pub const INITIAL_VIEW: &str = "inbox";

pub const SCREENS: &[Screen] = &[
    screen(Mode::Index, "Carta", Content::Threads),
    screen(Mode::Pager, "Carta · Message", Content::Message),
    screen(Mode::Compose, "Carta · Compose", Content::Draft),
    screen(
        Mode::Attachments,
        "Carta · Attachments",
        Content::Attachments,
    ),
    screen(Mode::Links, "Carta · Links", Content::Links),
    screen(
        Mode::FileTo,
        "Carta · Move to folder",
        Content::Destinations,
    ),
    screen(Mode::Views, "Carta · Mailboxes", Content::Mailboxes),
    screen(Mode::Help, "Carta · Keyboard shortcuts", Content::Shortcuts),
];

const fn screen(mode: Mode, title: &'static str, content: Content) -> Screen {
    Screen {
        mode,
        title,
        content,
    }
}

pub const VIEWS: &[View] = &[
    view("inbox", "Inbox", Folder::Inbox, ""),
    view("unread", "Unread", Folder::Inbox, "tag:unread"),
    view("recent", "Last 7 days", Folder::Inbox, "date:7d.."),
    view("archive", "Archive", Folder::Archive, ""),
    view("trash", "Trash", Folder::Trash, ""),
    view("drafts", "Drafts", Folder::Drafts, ""),
    view("starred", "Starred", Folder::Starred, ""),
    view("sent", "Sent", Folder::Sent, ""),
];

const fn view(id: &'static str, title: &'static str, folder: Folder, filter: &'static str) -> View {
    View {
        id,
        title,
        folder,
        filter,
    }
}

const fn binding(
    modes: &'static [Mode],
    keys: &'static [Key],
    actions: &'static [A],
    help: &'static str,
) -> Binding {
    Binding {
        modes,
        keys,
        actions,
        help,
        repeat: matches!(actions, [A::Move(_) | A::Page(_)]),
        alternative: None,
    }
}

use Key::{Char as C, Ctrl};

const fn open_message(keys: &'static [Key]) -> Binding {
    Binding {
        alternative: Some(Alternative {
            when: Condition::WritableFolder(Folder::Drafts),
            actions: &[A::ResumeDraft(Folder::Drafts)],
        }),
        ..binding(
            INDEX,
            keys,
            &[
                A::OpenThread {
                    prefer_tag: "unread",
                    target: Mode::Pager,
                },
                A::MarkRead,
            ],
            "Open message",
        )
    }
}

pub const BINDINGS: &[Binding] = &[
    open_message(&[C('o')]),
    open_message(&[Key::Enter]),
    binding(MAIL, &[C('j')], &[A::Move(1)], "Down"),
    binding(MAIL, &[C('k')], &[A::Move(-1)], "Up"),
    binding(MAIL, &[Key::Down], &[A::Move(1)], "Down"),
    binding(MAIL, &[Key::Up], &[A::Move(-1)], "Up"),
    binding(MAIL, &[Ctrl('d')], &[A::Move(5)], "Down five"),
    binding(MAIL, &[Ctrl('u')], &[A::Move(-5)], "Up five"),
    binding(MAIL, &[Key::PageDown], &[A::Page(1)], "Next page"),
    binding(MAIL, &[Key::PageUp], &[A::Page(-1)], "Previous page"),
    binding(MAIL, &[C('g'), C('g')], &[A::First], "First"),
    binding(MAIL, &[C('G')], &[A::Last], "Last"),
    binding(MAIL, &[Key::Home], &[A::First], "First"),
    binding(MAIL, &[Key::End], &[A::Last], "Last"),
    binding(INDEX, &[C('q')], &[A::Quit], "Quit"),
    binding(
        &[
            Mode::Pager,
            Mode::Compose,
            Mode::Attachments,
            Mode::Links,
            Mode::FileTo,
            Mode::Views,
            Mode::Help,
        ],
        &[C('q')],
        &[A::Back],
        "Back",
    ),
    binding(ALL, &[Key::Escape], &[A::Back], "Back"),
    binding(
        &[
            Mode::Index,
            Mode::Pager,
            Mode::Compose,
            Mode::Attachments,
            Mode::Links,
            Mode::FileTo,
            Mode::Views,
        ],
        &[C('?')],
        &[A::Screen(Mode::Help)],
        "Help",
    ),
    binding(
        MAIL,
        &[C('g'), C('f')],
        &[A::Screen(Mode::Views)],
        "Choose mailbox",
    ),
    binding(MAIL, &[C('g'), C('i')], &[A::View("inbox")], "Inbox"),
    binding(MAIL, &[C('g'), C('u')], &[A::View("unread")], "Unread"),
    binding(MAIL, &[C('g'), C('a')], &[A::View("archive")], "Archive"),
    binding(MAIL, &[C('g'), C('d')], &[A::View("drafts")], "Drafts"),
    binding(MAIL, &[C('g'), C('s')], &[A::View("starred")], "Starred"),
    binding(MAIL, &[C('g'), C('#')], &[A::View("trash")], "Trash"),
    binding(MAIL, &[C('b')], &[A::Sidebar], "Sidebar"),
    binding(MAIL, &[C('B')], &[A::Sidebar], "Sidebar"),
    binding(MAIL, &[C('-')], &[A::Sidebar], "Sidebar"),
    binding(MAIL, &[Key::Tab], &[A::CycleView(1)], "Next mailbox"),
    binding(
        MAIL,
        &[Key::BackTab],
        &[A::CycleView(-1)],
        "Previous mailbox",
    ),
    binding(INDEX, &[C('/')], &[A::Limit], "Limit this mailbox"),
    binding(INDEX, &[C('x')], &[A::TagThread], "Select thread"),
    binding(
        INDEX,
        &[C('X')],
        &[A::TargetTagged],
        "Act on selected threads",
    ),
    binding(
        MAIL,
        &[C('e')],
        &[
            A::ToggleTag("to-archive", &["to-trash", "spam-review"]),
            A::Refresh,
        ],
        "Stage archive",
    ),
    binding(
        MAIL,
        &[C('#')],
        &[
            A::ToggleTag("to-trash", &["to-archive", "spam-review", "unread"]),
            A::Refresh,
        ],
        "Stage trash",
    ),
    binding(
        MAIL,
        &[C('!')],
        &[
            A::ToggleTag("spam-review", &["to-archive", "to-trash", "unread"]),
            A::Refresh,
        ],
        "Flag for spam review",
    ),
    binding(
        MAIL,
        &[C('A')],
        &[
            A::MoveStaged(&[("to-archive", Folder::Archive), ("to-trash", Folder::Trash)]),
            A::ApplyMoves,
            A::Reindex,
            A::View("inbox"),
        ],
        "Apply pending moves",
    ),
    binding(
        MAIL,
        &[Ctrl('r')],
        &[A::Sync, A::Reindex, A::View("inbox")],
        "Synchronize mail",
    ),
    binding(
        INDEX,
        &[C('$')],
        &[A::Reindex, A::Refresh],
        "Refresh mailbox",
    ),
    binding(MAIL, &[C('c')], &[A::Compose], "Compose"),
    binding(MAIL, &[C('r')], &[A::Reply(false)], "Reply"),
    binding(MAIL, &[C('a')], &[A::Reply(true)], "Group reply"),
    binding(MAIL, &[C('f')], &[A::Forward], "Forward"),
    binding(MAIL, &[C('O')], &[A::OpenBrowser], "Open in browser"),
    binding(
        PAGER,
        &[C('n')],
        &[A::Message(1), A::MarkRead],
        "Next message in thread",
    ),
    binding(
        PAGER,
        &[C('p')],
        &[A::Message(-1), A::MarkRead],
        "Previous message in thread",
    ),
    binding(PAGER, &[C('o')], &[A::OpenBrowser], "Open in browser"),
    binding(PAGER, &[C('s')], &[A::SaveRaw], "Save raw message"),
    binding(VIEWS_SCREEN, &[C('j')], &[A::Move(1)], "Next mailbox"),
    binding(VIEWS_SCREEN, &[C('k')], &[A::Move(-1)], "Previous mailbox"),
    binding(VIEWS_SCREEN, &[Key::Down], &[A::Move(1)], "Next mailbox"),
    binding(VIEWS_SCREEN, &[Key::Up], &[A::Move(-1)], "Previous mailbox"),
    binding(
        VIEWS_SCREEN,
        &[Key::Enter],
        &[A::OpenMailbox],
        "Open mailbox",
    ),
    binding(
        &[Mode::Help, Mode::Compose],
        &[C('j')],
        &[A::Move(1)],
        "Down",
    ),
    binding(
        &[Mode::Help, Mode::Compose],
        &[C('k')],
        &[A::Move(-1)],
        "Up",
    ),
    binding(COMPOSE, &[C('e')], &[A::Edit], "Edit with editor"),
    binding(COMPOSE, &[C('p')], &[A::Postpone], "Save draft"),
    binding(COMPOSE, &[C('y')], &[A::Send], "Send"),
    binding(PAGER, &[C('`')], &[A::RawPager], "Toggle raw message"),
    binding(
        MAIL,
        &[C('U')],
        &[A::ToggleUnread, A::Refresh],
        "Toggle unread",
    ),
    binding(COMPOSE, &[C('d')], &[A::Discard], "Discard draft"),
    binding(PAGER, &[C('v')], &[A::Attachments], "Attachments"),
    binding(ATTACHMENTS, &[C('j')], &[A::Move(1)], "Next attachment"),
    binding(
        ATTACHMENTS,
        &[C('k')],
        &[A::Move(-1)],
        "Previous attachment",
    ),
    binding(ATTACHMENTS, &[Key::Down], &[A::Move(1)], "Next attachment"),
    binding(
        ATTACHMENTS,
        &[Key::Up],
        &[A::Move(-1)],
        "Previous attachment",
    ),
    binding(
        ATTACHMENTS,
        &[C('o')],
        &[A::OpenAttachment],
        "Open attachment",
    ),
    binding(
        ATTACHMENTS,
        &[Key::Enter],
        &[A::OpenAttachment],
        "Open attachment",
    ),
    binding(
        ATTACHMENTS,
        &[C('s')],
        &[A::SaveAttachment],
        "Save attachment",
    ),
    binding(
        MAIL,
        &[C('g'), C('G')],
        &[A::AccountFolder(0, Folder::Inbox)],
        "First account inbox",
    ),
    binding(
        MAIL,
        &[C('g'), C('P')],
        &[A::AccountFolder(1, Folder::Inbox)],
        "Second account inbox",
    ),
    binding(MAIL, &[C('l')], &[A::ChooseDestination], "Move to folder"),
    binding(FILE_TO, &[C('j')], &[A::Move(1)], "Next folder"),
    binding(FILE_TO, &[C('k')], &[A::Move(-1)], "Previous folder"),
    binding(FILE_TO, &[Key::Down], &[A::Move(1)], "Next folder"),
    binding(FILE_TO, &[Key::Up], &[A::Move(-1)], "Previous folder"),
    binding(
        FILE_TO,
        &[Key::Enter],
        &[A::FileMessages, A::Reindex, A::Back, A::Refresh],
        "Move here",
    ),
    binding(MAIL, &[C('L')], &[A::ShowLinks], "List links"),
    binding(LINKS, &[C('j')], &[A::Move(1)], "Next link"),
    binding(LINKS, &[C('k')], &[A::Move(-1)], "Previous link"),
    binding(LINKS, &[Key::Down], &[A::Move(1)], "Next link"),
    binding(LINKS, &[Key::Up], &[A::Move(-1)], "Previous link"),
    binding(LINKS, &[C('o')], &[A::OpenLink], "Open link"),
    binding(LINKS, &[Key::Enter], &[A::OpenLink], "Open link"),
    binding(
        &[Mode::Views, Mode::FileTo],
        &[C('/')],
        &[A::FilterMailboxes],
        "Filter mailboxes",
    ),
];
