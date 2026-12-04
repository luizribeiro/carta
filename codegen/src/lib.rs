#[cfg(feature = "emit")]
mod emit;

#[cfg(feature = "emit")]
pub use emit::generate;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Mode {
    Index,
    Pager,
    Compose,
    DraftAttachments,
    Attachments,
    Preview,
    Links,
    FileTo,
    Views,
    Help,
}

impl Mode {
    pub const ALL: [Self; 10] = [
        Self::Index,
        Self::Pager,
        Self::Compose,
        Self::DraftAttachments,
        Self::Attachments,
        Self::Preview,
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
    DraftAttachments,
    Mailboxes,
    Destinations,
    Attachments,
    Preview,
    Links,
    Shortcuts,
}

#[derive(Clone, Copy, Debug)]
pub enum ReadingLayout {
    Adaptive {
        side_at: u16,
        side_percent: u16,
        bottom_percent: u16,
    },
    Right(u16),
    Bottom(u16),
    Full,
}

#[derive(Clone, Copy, Debug)]
pub enum ThreadField {
    State,
    Age,
    Authors,
    Count,
    Subject,
}

#[derive(Clone, Copy, Debug)]
pub struct ThreadColumn {
    pub field: ThreadField,
    pub label: &'static str,
    pub width: Option<u16>,
    pub visible_at: u16,
}

#[derive(Clone, Copy, Debug)]
pub enum MessageField {
    Subject,
    From,
    To,
    Cc,
    Date,
    Position,
    Attachments,
}

#[derive(Clone, Copy, Debug)]
pub struct MessageColumn {
    pub field: MessageField,
    pub label: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum MousePane {
    Primary,
    Detail,
    Sidebar,
}

#[derive(Clone, Copy, Debug)]
pub enum ClickTarget {
    Thread,
    Selection,
    Sidebar,
}

#[derive(Clone, Copy, Debug)]
pub enum WheelTarget {
    Primary,
    Message,
}

#[derive(Clone, Copy, Debug)]
pub struct PointerRule {
    pub modes: &'static [Mode],
    pub pane: MousePane,
    pub click: Option<ClickTarget>,
    pub then: &'static [Action],
    pub alternative: Option<Alternative>,
    pub wheel: Option<WheelTarget>,
}

#[derive(Clone, Copy, Debug)]
pub struct Screen {
    pub mode: Mode,
    pub title: &'static str,
    pub content: Content,
    pub on_enter: &'static [Action],
    pub on_tick: &'static [Action],
    pub tag_badges: &'static [TagBadge],
    pub on_back: Option<BackRule>,
}

#[derive(Clone, Copy, Debug)]
pub struct TagBadge {
    pub tag: &'static str,
    pub label: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct BackRule {
    pub target: Option<Mode>,
    pub when: Option<Condition>,
    pub actions: &'static [Action],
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

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PromptId {
    Limit,
    FilterMailboxes,
    SaveRaw,
    SaveAttachment,
    ConfirmSend,
    ConfirmDiscard,
    AttachFile,
    RemoveAttachment,
}

impl PromptId {
    pub const ALL: [Self; 8] = [
        Self::Limit,
        Self::FilterMailboxes,
        Self::SaveRaw,
        Self::SaveAttachment,
        Self::ConfirmSend,
        Self::ConfirmDiscard,
        Self::AttachFile,
        Self::RemoveAttachment,
    ];
}

#[derive(Clone, Copy, Debug)]
pub enum PromptInitial {
    Empty,
    CurrentLimit,
    AttachmentFilename,
}

#[derive(Clone, Copy, Debug)]
pub enum TextInput {
    SetLimit,
    FilterMailboxes,
    SaveRaw,
    SaveAttachment,
    AttachFile,
    RemoveAttachment,
}

#[derive(Clone, Copy, Debug)]
pub enum PromptAccept {
    Text(TextInput),
    Confirm {
        word: &'static str,
        declined: &'static str,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Prompt {
    pub id: PromptId,
    pub label: &'static str,
    pub initial: PromptInitial,
    pub accept: PromptAccept,
    pub then: &'static [Action],
}

#[derive(Clone, Copy, Debug)]
pub enum DraftSource {
    New,
    Reply { all: bool },
    Forward { introduction: &'static str },
    Stored(Folder),
}

#[derive(Clone, Copy, Debug)]
pub enum SenderRule {
    SelectedMailbox,
    UniqueMessageFolder,
    OnlyAccount,
    FirstAccount,
}

#[derive(Clone, Copy, Debug)]
pub enum AttachmentFormat {
    Calendar,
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
        step: isize,
    },
    OpenMailbox,
    Message(isize),
    Back,
    Quit,
    View(&'static str),
    AccountFolder(usize, Folder),
    CycleView(isize),
    Screen(Mode),
    Sidebar,
    CycleReadingLayout,
    Prompt(PromptId),
    TagThread,
    TargetTagged,
    ToggleTag(&'static str, &'static [&'static str]),
    ClearReviewTag,
    StageMove {
        tag: &'static str,
        remove: &'static [&'static str],
    },
    MarkRead,
    ToggleUnread,
    RawPager,
    Attachments,
    OpenAttachment,
    PreviewAttachment {
        format: AttachmentFormat,
        target: Mode,
    },
    ShowLinks,
    OpenLink,
    Reindex,
    CancelLoad,
    Refresh,
    ApplyMoves {
        routes: &'static [(&'static str, Folder)],
        idle_view: &'static str,
    },
    DiscoverFolders,
    ChooseDestination,
    PrepareChooser {
        select_current: bool,
    },
    FileMessages {
        skip_on_back: Option<Mode>,
    },
    Sync {
        idle_view: &'static str,
    },
    PrepareDraft {
        source: DraftSource,
        sender: &'static [SenderRule],
    },
    Edit,
    OpenDraftAttachment,
    RemoveDraftAttachment,
    Postpone {
        folder: Folder,
        success: &'static str,
    },
    ClearDraft,
    Send {
        sent_copy: Folder,
        success: &'static str,
    },
    Status(&'static str),
    OpenMessage,
    OpenBrowser,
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
    pub source: ViewSource,
}

#[derive(Clone, Copy, Debug)]
pub enum ViewSource {
    Folder {
        folder: Folder,
        filter: &'static str,
    },
    PendingMoves,
    TagReview(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub enum Condition {
    AttachmentMime(&'static str),
    WritableFolder(Folder),
    HasDraft,
    LoadingMailbox,
    SplitReader,
    TagReview,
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

pub struct Program<'a> {
    pub initial_view: &'a str,
    pub initial_mode: Mode,
    pub refresh_seconds: u64,
    pub views: &'a [View],
    pub screens: &'a [Screen],
    pub prompts: &'a [Prompt],
    pub bindings: &'a [Binding],
    pub layouts: &'a [ReadingLayout],
    pub thread_columns: &'a [ThreadColumn],
    pub message_columns: &'a [MessageColumn],
    pub pointers: &'a [PointerRule],
}
