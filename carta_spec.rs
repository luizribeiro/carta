use carta_codegen::{
    Action as A, Alternative, AttachmentFormat, BackRule, Binding, Condition, Content, DraftSource,
    Folder, Key, Mode, Program, Prompt, PromptAccept, PromptId, PromptInitial, Screen, SenderRule,
    TagBadge, TextInput, View, ViewSource,
};
use carta_codegen::{
    ClickTarget, MessageColumn, MessageField, MousePane, PointerRule, ReadingLayout, ThreadColumn,
    ThreadField, WheelTarget,
};

const MAIL: &[Mode] = &[Mode::Index, Mode::Pager];
const INDEX: &[Mode] = &[Mode::Index];
const PAGER: &[Mode] = &[Mode::Pager];
const FILE_TO: &[Mode] = &[Mode::FileTo];
const ATTACHMENTS: &[Mode] = &[Mode::Attachments];
const ATTACHMENT_LISTS: &[Mode] = &[Mode::Attachments, Mode::DraftAttachments];
const PREVIEW: &[Mode] = &[Mode::Preview];
const LINKS: &[Mode] = &[Mode::Links];
const COMPOSE: &[Mode] = &[Mode::Compose];
const VIEWS_SCREEN: &[Mode] = &[Mode::Views];
const ALL: &[Mode] = &Mode::ALL;

pub const INITIAL_MODE: Mode = Mode::Index;
pub const INITIAL_VIEW: &str = "inbox";

pub const PROGRAM: Program<'static> = Program {
    initial_view: INITIAL_VIEW,
    initial_mode: INITIAL_MODE,
    refresh_seconds: 90,
    views: VIEWS,
    screens: SCREENS,
    prompts: PROMPTS,
    bindings: BINDINGS,
    layouts: READING_LAYOUTS,
    thread_columns: THREAD_COLUMNS,
    message_columns: MESSAGE_COLUMNS,
    pointers: POINTERS,
};

const READING_LAYOUTS: &[ReadingLayout] = &[
    ReadingLayout::Adaptive {
        side_at: 160,
        side_percent: 59,
        bottom_percent: 58,
    },
    ReadingLayout::Right(58),
    ReadingLayout::Bottom(58),
    ReadingLayout::Full,
];

const THREAD_COLUMNS: &[ThreadColumn] = &[
    column(ThreadField::State, "", Some(2), 0),
    column(ThreadField::Age, "Age", Some(5), 20),
    column(ThreadField::Authors, "Correspondents", Some(22), 47),
    column(ThreadField::Count, "Msgs", Some(5), 64),
    column(ThreadField::Subject, "Subject", None, 0),
];

const fn column(
    field: ThreadField,
    label: &'static str,
    width: Option<u16>,
    visible_at: u16,
) -> ThreadColumn {
    ThreadColumn {
        field,
        label,
        width,
        visible_at,
    }
}

const MESSAGE_COLUMNS: &[MessageColumn] = &[
    metadata(MessageField::Subject, "Subject"),
    metadata(MessageField::From, "From"),
    metadata(MessageField::Date, "Date"),
    metadata(MessageField::To, "To"),
    metadata(MessageField::Cc, "Cc"),
    metadata(MessageField::Position, ""),
    metadata(MessageField::Attachments, "Attachments"),
];

const fn metadata(field: MessageField, label: &'static str) -> MessageColumn {
    MessageColumn { field, label }
}

const fn read_thread(step: isize) -> [A; 2] {
    [
        A::OpenThread {
            prefer_tag: "unread",
            target: Mode::Pager,
            step,
        },
        A::MarkRead,
    ]
}

const READ_THREAD: &[A] = &read_thread(0);

const POINTERS: &[PointerRule] = &[
    PointerRule {
        modes: MAIL,
        pane: MousePane::Primary,
        click: Some(ClickTarget::Thread),
        then: READ_THREAD,
        alternative: Some(OPEN_STORED_DRAFT),
        wheel: Some(WheelTarget::Primary),
    },
    PointerRule {
        modes: PAGER,
        pane: MousePane::Detail,
        click: None,
        then: &[],
        alternative: None,
        wheel: Some(WheelTarget::Message),
    },
    PointerRule {
        modes: VIEWS_SCREEN,
        pane: MousePane::Primary,
        click: Some(ClickTarget::Selection),
        then: &[A::OpenMailbox],
        alternative: None,
        wheel: Some(WheelTarget::Primary),
    },
    PointerRule {
        modes: &[
            Mode::FileTo,
            Mode::Links,
            Mode::Attachments,
            Mode::DraftAttachments,
        ],
        pane: MousePane::Primary,
        click: Some(ClickTarget::Selection),
        then: &[],
        alternative: None,
        wheel: Some(WheelTarget::Primary),
    },
    PointerRule {
        modes: &[Mode::Compose, Mode::Help, Mode::Preview],
        pane: MousePane::Primary,
        click: None,
        then: &[],
        alternative: None,
        wheel: Some(WheelTarget::Primary),
    },
    PointerRule {
        modes: MAIL,
        pane: MousePane::Sidebar,
        click: Some(ClickTarget::Sidebar),
        then: &[],
        alternative: None,
        wheel: None,
    },
];

const MOVE_ROUTES: &[(&str, Folder)] =
    &[("to-archive", Folder::Archive), ("to-trash", Folder::Trash)];
const TRIAGE_BADGES: &[TagBadge] = &[
    TagBadge {
        tag: "to-archive",
        label: "archive",
    },
    TagBadge {
        tag: "to-trash",
        label: "trash",
    },
    TagBadge {
        tag: "spam-review",
        label: "spam review",
    },
];

pub const SCREENS: &[Screen] = &[
    Screen {
        tag_badges: TRIAGE_BADGES,
        on_tick: &[A::Refresh],
        ..screen(Mode::Index, "Carta", Content::Threads)
    },
    Screen {
        on_back: Some(BackRule {
            target: Some(Mode::Index),
            when: None,
            actions: &[A::Refresh],
        }),
        tag_badges: TRIAGE_BADGES,
        ..screen(Mode::Pager, "Carta · Message", Content::Message)
    },
    Screen {
        on_back: Some(BackRule {
            target: None,
            when: Some(Condition::HasDraft),
            actions: &[A::Status("Draft retained. Open compose to resume.")],
        }),
        ..screen(Mode::Compose, "Carta · Compose", Content::Draft)
    },
    screen(
        Mode::DraftAttachments,
        "Carta · Draft attachments",
        Content::DraftAttachments,
    ),
    screen(
        Mode::Attachments,
        "Carta · Attachments",
        Content::Attachments,
    ),
    screen(
        Mode::Preview,
        "Carta · Calendar invitation",
        Content::Preview,
    ),
    screen(Mode::Links, "Carta · Links", Content::Links),
    Screen {
        on_enter: &[A::PrepareChooser {
            select_current: false,
        }],
        ..screen(
            Mode::FileTo,
            "Carta · Move to folder",
            Content::Destinations,
        )
    },
    Screen {
        on_enter: &[A::PrepareChooser {
            select_current: true,
        }],
        ..screen(Mode::Views, "Carta · Mailboxes", Content::Mailboxes)
    },
    screen(Mode::Help, "Carta · Keyboard shortcuts", Content::Shortcuts),
];

const fn screen(mode: Mode, title: &'static str, content: Content) -> Screen {
    Screen {
        mode,
        title,
        content,
        on_enter: &[],
        on_tick: &[],
        on_back: None,
        tag_badges: &[],
    }
}

pub const PROMPTS: &[Prompt] = &[
    text_prompt(
        PromptId::Limit,
        "Limit (Notmuch query)",
        PromptInitial::CurrentLimit,
        TextInput::SetLimit,
    ),
    text_prompt(
        PromptId::FilterMailboxes,
        "Filter mailboxes",
        PromptInitial::Empty,
        TextInput::FilterMailboxes,
    ),
    text_prompt(
        PromptId::SaveRaw,
        "Save message to path",
        PromptInitial::Empty,
        TextInput::SaveRaw,
    ),
    text_prompt(
        PromptId::SaveAttachment,
        "Save attachment to path",
        PromptInitial::AttachmentFilename,
        TextInput::SaveAttachment,
    ),
    text_prompt(
        PromptId::AttachFile,
        "Attach file",
        PromptInitial::Empty,
        TextInput::AttachFile,
    ),
    text_prompt(
        PromptId::RemoveAttachment,
        "Remove attachment number",
        PromptInitial::Empty,
        TextInput::RemoveAttachment,
    ),
    Prompt {
        id: PromptId::ConfirmSend,
        label: "to send",
        initial: PromptInitial::Empty,
        accept: PromptAccept::Confirm {
            word: "yes",
            declined: "Send cancelled",
        },
        then: &[A::Send {
            sent_copy: Folder::Sent,
            success: "Message sent",
        }],
    },
    Prompt {
        id: PromptId::ConfirmDiscard,
        label: "to close the draft editor",
        initial: PromptInitial::Empty,
        accept: PromptAccept::Confirm {
            word: "discard",
            declined: "Discard cancelled",
        },
        then: &[
            A::ClearDraft,
            A::Back,
            A::Status("Editor session discarded"),
        ],
    },
];

const fn text_prompt(
    id: PromptId,
    label: &'static str,
    initial: PromptInitial,
    input: TextInput,
) -> Prompt {
    Prompt {
        id,
        label,
        initial,
        accept: PromptAccept::Text(input),
        then: &[],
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
    View {
        id: "pending-moves",
        title: "Pending moves",
        source: ViewSource::PendingMoves,
    },
    View {
        id: "spam-review",
        title: "Spam review",
        source: ViewSource::TagReview("spam-review"),
    },
];

const fn view(id: &'static str, title: &'static str, folder: Folder, filter: &'static str) -> View {
    View {
        id,
        title,
        source: ViewSource::Folder { folder, filter },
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
        repeat: matches!(
            actions,
            [A::Move(_) | A::Page(_)] | [A::Message(_), A::MarkRead]
        ),
        alternative: None,
    }
}

use Key::{Char as C, Ctrl};

const MESSAGE_SENDERS: &[SenderRule] = &[
    SenderRule::SelectedMailbox,
    SenderRule::UniqueMessageFolder,
    SenderRule::OnlyAccount,
];
const NEW_SENDERS: &[SenderRule] = &[SenderRule::SelectedMailbox, SenderRule::FirstAccount];

const fn prepare(source: DraftSource, sender: &'static [SenderRule]) -> A {
    A::PrepareDraft { source, sender }
}

const COMPOSE_NEW: &[A] = &[
    prepare(DraftSource::New, NEW_SENDERS),
    A::Screen(Mode::Compose),
    A::Edit,
];
const COMPOSE_STORED: &[A] = &[
    prepare(DraftSource::Stored(Folder::Drafts), MESSAGE_SENDERS),
    A::Screen(Mode::Compose),
    A::Edit,
];

const fn compose_message() -> Binding {
    Binding {
        alternative: Some(Alternative {
            when: Condition::HasDraft,
            actions: &[A::Screen(Mode::Compose)],
        }),
        ..binding(MAIL, &[C('c')], COMPOSE_NEW, "Compose")
    }
}

const OPEN_STORED_DRAFT: Alternative = Alternative {
    when: Condition::WritableFolder(Folder::Drafts),
    actions: COMPOSE_STORED,
};

const fn open_message(keys: &'static [Key]) -> Binding {
    Binding {
        alternative: Some(OPEN_STORED_DRAFT),
        ..binding(INDEX, keys, READ_THREAD, "Open message")
    }
}

const fn browse_or_scroll(
    keys: &'static [Key],
    scroll: &'static [A],
    browse: &'static [A],
    label: &'static str,
) -> Binding {
    Binding {
        alternative: Some(Alternative {
            when: Condition::SplitReader,
            actions: browse,
        }),
        ..binding(MAIL, keys, scroll, label)
    }
}

const fn open_attachment(keys: &'static [Key]) -> Binding {
    Binding {
        alternative: Some(Alternative {
            when: Condition::AttachmentMime("text/calendar"),
            actions: &[A::PreviewAttachment {
                format: AttachmentFormat::Calendar,
                target: Mode::Preview,
            }],
        }),
        ..binding(ATTACHMENTS, keys, &[A::OpenAttachment], "Open attachment")
    }
}

pub const BINDINGS: &[Binding] = &[
    open_message(&[C('o')]),
    open_message(&[Key::Enter]),
    browse_or_scroll(
        &[C('j')],
        &[A::Move(1)],
        &read_thread(1),
        "Next thread or scroll down",
    ),
    browse_or_scroll(
        &[C('k')],
        &[A::Move(-1)],
        &read_thread(-1),
        "Previous thread or scroll up",
    ),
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
            Mode::DraftAttachments,
            Mode::Attachments,
            Mode::Preview,
            Mode::Links,
            Mode::FileTo,
            Mode::Views,
            Mode::Help,
        ],
        &[C('q')],
        &[A::Back],
        "Back",
    ),
    Binding {
        alternative: Some(Alternative {
            when: Condition::LoadingMailbox,
            actions: &[A::CancelLoad],
        }),
        ..binding(ALL, &[Key::Escape], &[A::Back], "Back or cancel loading")
    },
    binding(
        &[
            Mode::Index,
            Mode::Pager,
            Mode::Compose,
            Mode::DraftAttachments,
            Mode::Attachments,
            Mode::Preview,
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
        &[A::DiscoverFolders, A::Screen(Mode::Views)],
        "Choose mailbox",
    ),
    binding(MAIL, &[C('g'), C('i')], &[A::View("inbox")], "Inbox"),
    binding(MAIL, &[C('g'), C('u')], &[A::View("unread")], "Unread"),
    binding(MAIL, &[C('g'), C('a')], &[A::View("archive")], "Archive"),
    binding(MAIL, &[C('g'), C('d')], &[A::View("drafts")], "Drafts"),
    binding(MAIL, &[C('g'), C('s')], &[A::View("starred")], "Starred"),
    binding(MAIL, &[C('g'), C('#')], &[A::View("trash")], "Trash"),
    binding(
        MAIL,
        &[C('g'), C('m')],
        &[A::View("pending-moves")],
        "Pending moves",
    ),
    binding(
        MAIL,
        &[C('g'), C('!')],
        &[A::View("spam-review")],
        "Spam review",
    ),
    binding(
        MAIL,
        &[C('P')],
        &[A::CycleReadingLayout],
        "Change reading panes",
    ),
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
    binding(
        INDEX,
        &[C('/')],
        &[A::Prompt(PromptId::Limit)],
        "Limit this mailbox",
    ),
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
        &[A::StageMove {
            tag: "to-archive",
            remove: &["to-trash", "spam-review"],
        }],
        "Stage archive",
    ),
    binding(
        MAIL,
        &[C('#')],
        &[A::StageMove {
            tag: "to-trash",
            remove: &["to-archive", "spam-review", "unread"],
        }],
        "Stage trash",
    ),
    Binding {
        alternative: Some(Alternative {
            when: Condition::TagReview,
            actions: &[A::ClearReviewTag],
        }),
        ..binding(
            MAIL,
            &[C('!')],
            &[A::ToggleTag(
                "spam-review",
                &["to-archive", "to-trash", "unread"],
            )],
            "Toggle spam review flag",
        )
    },
    binding(
        MAIL,
        &[C('A')],
        &[A::ApplyMoves {
            routes: MOVE_ROUTES,
            idle_view: "inbox",
        }],
        "Apply pending moves",
    ),
    binding(
        MAIL,
        &[Ctrl('r')],
        &[A::Sync { idle_view: "inbox" }],
        "Synchronize mail",
    ),
    binding(INDEX, &[C('$')], &[A::Reindex], "Refresh mailbox"),
    compose_message(),
    binding(
        MAIL,
        &[C('r')],
        &[
            prepare(DraftSource::Reply { all: false }, MESSAGE_SENDERS),
            A::Screen(Mode::Compose),
            A::Edit,
        ],
        "Reply",
    ),
    binding(
        MAIL,
        &[C('a')],
        &[
            prepare(DraftSource::Reply { all: true }, MESSAGE_SENDERS),
            A::Screen(Mode::Compose),
            A::Edit,
        ],
        "Group reply",
    ),
    binding(
        MAIL,
        &[C('f')],
        &[
            prepare(
                DraftSource::Forward {
                    introduction: "---------- Forwarded message ----------",
                },
                MESSAGE_SENDERS,
            ),
            A::Screen(Mode::Compose),
            A::Edit,
        ],
        "Forward",
    ),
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
    binding(PAGER, &[C('o')], &[A::OpenMessage], "Open message"),
    binding(
        PAGER,
        &[C('s')],
        &[A::Prompt(PromptId::SaveRaw)],
        "Save raw message",
    ),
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
    binding(
        COMPOSE,
        &[C('v')],
        &[A::Screen(Mode::DraftAttachments)],
        "Draft attachments",
    ),
    binding(
        COMPOSE,
        &[C('p')],
        &[A::Postpone {
            folder: Folder::Drafts,
            success: "Draft saved",
        }],
        "Save draft",
    ),
    binding(
        &[Mode::Compose, Mode::DraftAttachments],
        &[C('a')],
        &[A::Prompt(PromptId::AttachFile)],
        "Attach file",
    ),
    binding(
        COMPOSE,
        &[C('x')],
        &[A::Prompt(PromptId::RemoveAttachment)],
        "Remove attachment",
    ),
    binding(
        &[Mode::DraftAttachments],
        &[C('x')],
        &[A::RemoveDraftAttachment],
        "Remove selected attachment",
    ),
    binding(
        &[Mode::DraftAttachments],
        &[C('o')],
        &[A::OpenDraftAttachment],
        "Open attachment",
    ),
    binding(
        &[Mode::DraftAttachments],
        &[Key::Enter],
        &[A::OpenDraftAttachment],
        "Open attachment",
    ),
    binding(
        COMPOSE,
        &[C('y')],
        &[A::Prompt(PromptId::ConfirmSend)],
        "Send",
    ),
    binding(PAGER, &[C('`')], &[A::RawPager], "Toggle raw message"),
    binding(MAIL, &[C('U')], &[A::ToggleUnread], "Toggle unread"),
    binding(
        COMPOSE,
        &[C('d')],
        &[A::Prompt(PromptId::ConfirmDiscard)],
        "Discard draft",
    ),
    binding(
        PAGER,
        &[C('v')],
        &[A::Attachments, A::Screen(Mode::Attachments)],
        "Attachments",
    ),
    binding(
        ATTACHMENT_LISTS,
        &[C('j')],
        &[A::Move(1)],
        "Next attachment",
    ),
    binding(
        ATTACHMENT_LISTS,
        &[C('k')],
        &[A::Move(-1)],
        "Previous attachment",
    ),
    binding(
        ATTACHMENT_LISTS,
        &[Key::Down],
        &[A::Move(1)],
        "Next attachment",
    ),
    binding(
        ATTACHMENT_LISTS,
        &[Key::Up],
        &[A::Move(-1)],
        "Previous attachment",
    ),
    open_attachment(&[C('o')]),
    open_attachment(&[Key::Enter]),
    binding(
        ATTACHMENTS,
        &[C('O')],
        &[A::OpenAttachment],
        "Open in system viewer",
    ),
    binding(
        ATTACHMENTS,
        &[C('s')],
        &[A::Prompt(PromptId::SaveAttachment)],
        "Save attachment",
    ),
    binding(PREVIEW, &[C('j')], &[A::Move(1)], "Scroll down"),
    binding(PREVIEW, &[C('k')], &[A::Move(-1)], "Scroll up"),
    binding(PREVIEW, &[Key::Down], &[A::Move(1)], "Scroll down"),
    binding(PREVIEW, &[Key::Up], &[A::Move(-1)], "Scroll up"),
    binding(PREVIEW, &[Key::PageDown], &[A::Page(1)], "Next page"),
    binding(PREVIEW, &[Key::PageUp], &[A::Page(-1)], "Previous page"),
    binding(PREVIEW, &[C('g'), C('g')], &[A::First], "First"),
    binding(PREVIEW, &[C('G')], &[A::Last], "Last"),
    binding(PREVIEW, &[Key::Home], &[A::First], "First"),
    binding(PREVIEW, &[Key::End], &[A::Last], "Last"),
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
    binding(
        MAIL,
        &[C('l')],
        &[A::ChooseDestination, A::Screen(Mode::FileTo)],
        "Move to folder",
    ),
    binding(FILE_TO, &[C('j')], &[A::Move(1)], "Next folder"),
    binding(FILE_TO, &[C('k')], &[A::Move(-1)], "Previous folder"),
    binding(FILE_TO, &[Key::Down], &[A::Move(1)], "Next folder"),
    binding(FILE_TO, &[Key::Up], &[A::Move(-1)], "Previous folder"),
    binding(
        FILE_TO,
        &[Key::Enter],
        &[A::FileMessages {
            skip_on_back: Some(Mode::Pager),
        }],
        "Move here",
    ),
    binding(
        MAIL,
        &[C('L')],
        &[A::ShowLinks, A::Screen(Mode::Links)],
        "List links",
    ),
    binding(LINKS, &[C('j')], &[A::Move(1)], "Next link"),
    binding(LINKS, &[C('k')], &[A::Move(-1)], "Previous link"),
    binding(LINKS, &[Key::Down], &[A::Move(1)], "Next link"),
    binding(LINKS, &[Key::Up], &[A::Move(-1)], "Previous link"),
    binding(LINKS, &[C('o')], &[A::OpenLink], "Open link"),
    binding(LINKS, &[Key::Enter], &[A::OpenLink], "Open link"),
    binding(
        &[Mode::Views, Mode::FileTo],
        &[C('/')],
        &[A::Prompt(PromptId::FilterMailboxes)],
        "Filter mailboxes",
    ),
];
