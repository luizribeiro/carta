#[cfg(feature = "emit")]
mod emit;

#[cfg(feature = "emit")]
pub use emit::generate;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Mode {
    Index,
    Pager,
    Compose,
    Attachments,
    Links,
    FileTo,
    Views,
    Help,
}

impl Mode {
    pub const ALL: [Self; 8] = [
        Self::Index,
        Self::Pager,
        Self::Compose,
        Self::Attachments,
        Self::Links,
        Self::FileTo,
        Self::Views,
        Self::Help,
    ];
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Content {
    Threads,
    Message,
    Draft,
    Mailboxes,
    Destinations,
    Attachments,
    Links,
    Shortcuts,
}

#[derive(Clone, Copy, Debug)]
pub struct Screen {
    pub mode: Mode,
    pub title: &'static str,
    pub content: Content,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Enter,
    Escape,
    Tab,
    BackTab,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Move(isize),
    Page(isize),
    First,
    Last,
    OpenThread {
        prefer_tag: &'static str,
        target: Mode,
    },
    OpenMailbox,
    ResumeDraft(Folder),
    Message(isize),
    Back,
    Quit,
    View(&'static str),
    AccountFolder(usize, Folder),
    CycleView(isize),
    Screen(Mode),
    Sidebar,
    Limit,
    FilterMailboxes,
    TagThread,
    TargetTagged,
    ToggleTag(&'static str, &'static [&'static str]),
    MarkRead,
    ToggleUnread,
    RawPager,
    Attachments,
    OpenAttachment,
    SaveAttachment,
    ShowLinks,
    OpenLink,
    Reindex,
    Refresh,
    MoveStaged(&'static [(&'static str, Folder)]),
    ApplyMoves,
    ChooseDestination,
    FileMessages,
    Sync,
    Compose,
    Reply(bool),
    Forward,
    Edit,
    Postpone,
    Discard,
    Send,
    OpenBrowser,
    SaveRaw,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Folder {
    Inbox,
    Archive,
    Trash,
    Drafts,
    Starred,
    Sent,
}

#[derive(Clone, Copy, Debug)]
pub struct View {
    pub id: &'static str,
    pub title: &'static str,
    pub folder: Folder,
    pub filter: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub enum Condition {
    WritableFolder(Folder),
}

#[derive(Clone, Copy, Debug)]
pub struct Alternative {
    pub when: Condition,
    pub actions: &'static [Action],
}

#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub modes: &'static [Mode],
    pub keys: &'static [Key],
    pub actions: &'static [Action],
    pub help: &'static str,
    pub repeat: bool,
    pub alternative: Option<Alternative>,
}
