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
    FileTo,
    Views,
    Help,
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
    Open,
    Message(isize),
    Back,
    Quit,
    View(&'static str),
    AccountFolder(usize, Folder),
    CycleView(isize),
    Screen(Mode),
    Sidebar,
    Limit,
    TagThread,
    TargetTagged,
    ToggleTag(&'static str, &'static [&'static str]),
    MarkRead,
    ToggleUnread,
    RawPager,
    Attachments,
    OpenAttachment,
    SaveAttachment,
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
pub struct Binding {
    pub modes: &'static [Mode],
    pub keys: &'static [Key],
    pub actions: &'static [Action],
    pub help: &'static str,
    pub repeat: bool,
}
