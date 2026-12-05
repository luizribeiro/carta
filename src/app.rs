use crate::generated::Lookup;
use crate::{
    backend::{Attachment, Backend, Message, Row},
    compose::{
        DraftSession, EditorJob, EditorPreparation, OutgoingAttachment, read_outgoing_attachment,
    },
    config::{Config, folder_query},
    folders, generated,
    loader::{Cancellation, LoadResult, Loader},
    mail_moves::{self, TagDelta, TagToggle},
    operations,
    terminal::{
        self, Frame, Input, Pointer, PointerAction, PointerPane, SplitPane, SplitPlacement,
        ThreadRow, ThreadRows, one_line,
    },
    viewport::{PreviewResult, ScrollPosition, TextPreview},
};
use anyhow::{Context, Result, ensure};
use carta_codegen::{
    Action, AttachmentFormat, ClickTarget, Condition, Content, DraftSource, Folder, Key,
    MessageField, Mode, MousePane, PromptId, PromptInitial, ReadingLayout, SenderRule, TagBadge,
    TextInput, ThreadField, ViewSource, WheelTarget,
};
use iocraft::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use smol::channel::{self, Receiver, Sender};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::PathBuf,
    sync::Arc,
    thread,
};

#[derive(Clone, PartialEq, Eq)]
struct Mailbox {
    id: String,
    title: String,
    query: String,
    account: Option<usize>,
    folder: Option<Folder>,
    physical: Option<String>,
    discovered: bool,
    review: Option<Review>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Review {
    PendingMoves,
    Tag(&'static str),
}

impl Mailbox {
    fn includes_excluded(&self) -> bool {
        matches!(self.review, Some(Review::Tag(_)))
    }
}

struct PendingMailbox {
    ticket: u64,
    view: Mailbox,
    limit: String,
    switch: bool,
    output: MailboxOutput,
    loaded_notice: Option<&'static str>,
}

enum MailboxOutput {
    Awaiting,
    Showing,
    Replacing(Vec<Row>),
}

struct ThreadRequest {
    query: String,
    thread: String,
    include_excluded: bool,
}

enum ReadRequest {
    Thread(ThreadRequest),
    Message {
        input: MessageInput,
        viewport: (u16, u16),
    },
    List {
        view: Mailbox,
        source: MessageSource,
        kind: MessageList,
    },
    Attachment {
        source: AttachmentSource,
        output: AttachmentOutput,
    },
    DraftAttachment {
        name: String,
        bytes: Arc<Vec<u8>>,
    },
    FilingSources {
        view: Mailbox,
        selection: MailSelection,
    },
    Draft(DraftRequest),
    Editor(EditorPreparation),
    RawPager {
        input: RawInput,
        viewport: (u16, u16),
    },
    MessageCommand(RawSource),
    DiscoverFolders,
}

enum RawInput {
    Read(RawSource),
    Rewrap(Arc<String>),
}

#[derive(Clone, Copy)]
enum MessageCommand {
    Open,
    Browser,
}

impl MessageCommand {
    fn command(self, config: &Config) -> &[String] {
        match self {
            Self::Open => &config.open_command,
            Self::Browser => &config.browser_command,
        }
    }

    fn loading(self) -> &'static str {
        match self {
            Self::Open => "Preparing message to open… · Esc cancels",
            Self::Browser => "Preparing message for browser… · Esc cancels",
        }
    }

    fn cancelled(self) -> &'static str {
        match self {
            Self::Open => "Message open cancelled",
            Self::Browser => "Browser open cancelled",
        }
    }
}

struct RawSource {
    view: Mailbox,
    message: MessageSource,
}

impl RawSource {
    fn read(self, backend: &Backend, config: &Config) -> Result<Vec<u8>> {
        let id = self.message.resolve(backend)?;
        match message_file(backend, config, &self.view, &id)? {
            Some((_, path)) => fs::read(path).context("read selected Maildir file"),
            None => backend.raw(&id),
        }
    }
}

struct DraftRequest {
    view: Mailbox,
    message: DraftMessage,
    source: DraftSource,
    senders: &'static [SenderRule],
}

enum DraftMessage {
    Open(Box<Message>),
    Thread(ThreadRequest),
}

struct AttachmentSource {
    view: Mailbox,
    message: String,
    part: usize,
}

impl AttachmentSource {
    fn read(&self, backend: &Backend, config: &Config) -> Result<Vec<u8>> {
        let copy = message_file(backend, config, &self.view, &self.message)?;
        backend.attachment(
            &self.message,
            copy.as_ref().map(|(index, path)| (*index, path.as_path())),
            self.part,
        )
    }
}

enum AttachmentOutput {
    Preview(AttachmentFormat),
    Viewer(String),
}

enum MessageInput {
    Read {
        view: Mailbox,
        id: String,
        files: Vec<PathBuf>,
    },
    Rewrap {
        message: Message,
        cleaned: Option<Arc<String>>,
    },
}

enum MessageSource {
    Message(String),
    Thread(ThreadRequest),
}

impl MessageSource {
    fn resolve(self, backend: &Backend) -> Result<String> {
        match self {
            Self::Message(id) => Ok(id),
            Self::Thread(request) => read_thread_headers(backend, request)?
                .pop()
                .map(|message| message.id)
                .context("no messages match this view"),
        }
    }
}

#[derive(Clone, Copy)]
enum MessageList {
    Attachments,
    Links,
}

impl MessageList {
    fn loading(self) -> &'static str {
        match self {
            Self::Attachments => "Loading attachments… · Esc cancels",
            Self::Links => "Loading links… · Esc cancels",
        }
    }

    fn cancelled(self) -> &'static str {
        match self {
            Self::Attachments => "Attachment list cancelled",
            Self::Links => "Link list cancelled",
        }
    }
}

struct PendingThread {
    row: usize,
    id: String,
    prefer_tag: &'static str,
    preview: Option<ThreadHeaders>,
    opened: bool,
}

impl PendingThread {
    fn locate(&self, rows: &[Row]) -> Option<usize> {
        if rows.get(self.row).is_some_and(|row| row.id == self.id) {
            Some(self.row)
        } else {
            rows.iter().position(|row| row.id == self.id)
        }
    }
}

enum ReadTarget {
    Thread(PendingThread),
    Message { position: usize, id: String },
    List(MessageList),
    Preview(Mode),
    OpenAttachment,
    FilingSources,
    Folders,
    Draft,
    Editor,
    RawPager,
    MessageCommand(MessageCommand),
}

struct PendingRead {
    ticket: u64,
    target: ReadTarget,
    tag_changes: BTreeMap<String, Vec<TagDelta>>,
}

impl PendingRead {
    fn new(ticket: u64, target: ReadTarget) -> Self {
        Self {
            ticket,
            target,
            tag_changes: BTreeMap::new(),
        }
    }

    fn apply_tags(&self, message: &mut Message) {
        if let Some(changes) = self.tag_changes.get(&message.id) {
            for change in changes {
                change.apply_to(&mut message.tags);
            }
        }
    }
}

struct ThreadHeaders {
    messages: Vec<Message>,
    selected: usize,
}

pub enum ReaderResult {
    Headers(Vec<Message>),
    Body {
        message: Message,
        cleaned: Option<Arc<String>>,
        page: FirstBodyPage,
    },
    Attachments(Vec<Attachment>),
    Links(Vec<String>),
    Preview(String),
    OpenAttachment {
        directory: tempfile::TempDir,
        path: PathBuf,
    },
    FilingSources {
        sources: Vec<operations::MaildirSource>,
        folders: Vec<String>,
    },
    Folders(Vec<String>),
    Draft(Box<DraftSession>),
    Editor(EditorJob),
    RawPager {
        text: Arc<String>,
        page: FirstBodyPage,
    },
    MessageCommand(Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppUpdate {
    Keep,
    Redraw,
    Exit,
    Suspend,
}

pub struct FirstBodyPage {
    width: u16,
    prepared_rows: u16,
    lines: Vec<String>,
}

impl FirstBodyPage {
    fn window(&self, width: u16, height: u16, offset: usize) -> Option<(usize, Vec<String>)> {
        let rows = &self.lines;
        let height = usize::from(height);
        let complete = rows.len() < usize::from(self.prepared_rows);
        if width != self.width || (!complete && offset.saturating_add(height) > rows.len()) {
            return None;
        }
        let start = offset.min(rows.len().saturating_sub(height));
        Some((
            start,
            rows.iter().skip(start).take(height).cloned().collect(),
        ))
    }
}

enum MailWrite {
    MarkRead(String),
    UpdateTags(TagJob),
    Maintain(Maintenance),
    File {
        folder: String,
        discovered: bool,
        sources: Vec<operations::MaildirSource>,
    },
    WriteDraft {
        draft: Box<DraftSession>,
        task: DraftWrite,
    },
    Export {
        source: ExportSource,
        path: PathBuf,
    },
}

enum ExportSource {
    Message(RawSource),
    Attachment(AttachmentSource),
}

impl ExportSource {
    fn read(self, backend: &Backend, config: &Config) -> Result<Vec<u8>> {
        match self {
            Self::Message(source) => source.read(backend, config),
            Self::Attachment(source) => source.read(backend, config),
        }
    }

    fn saving(&self) -> &'static str {
        match self {
            Self::Message(_) => "Saving message source…",
            Self::Attachment(_) => "Saving attachment…",
        }
    }
}

pub enum WriteResult {
    MarkedRead {
        id: String,
        result: Result<()>,
    },
    TagsUpdated {
        advance: Option<TriageAdvance>,
        changes: BTreeMap<String, TagDelta>,
        result: Result<()>,
    },
    MaintenanceReindexing,
    MaintenanceFinished(Result<()>),
    FilingReindexing,
    FilingFinished {
        remaining: Vec<operations::MaildirSource>,
        result: Result<()>,
    },
    DraftWriteReindexing,
    DraftWritten {
        indexed: Result<()>,
        warning: Option<anyhow::Error>,
    },
    DraftWriteFailed {
        draft: Box<DraftSession>,
        error: anyhow::Error,
    },
    ExportFinished {
        path: PathBuf,
        result: Result<()>,
    },
}

#[derive(Clone, Copy)]
enum Maintenance {
    Sync,
    ApplyMoves(&'static [(&'static str, Folder)]),
    Reindex,
}

impl Maintenance {
    fn running(self) -> &'static str {
        match self {
            Self::Sync => "Mail sync is running",
            Self::ApplyMoves(_) => "Pending moves are running",
            Self::Reindex => "Mail indexing is running",
        }
    }

    fn label(self, reindexing: bool) -> &'static str {
        match (self, reindexing) {
            (Self::Sync, false) => "Synchronizing mail…",
            (Self::Sync, true) => "Indexing synchronized mail…",
            (Self::ApplyMoves(_), false) => "Applying pending moves…",
            (Self::ApplyMoves(_), true) => "Indexing moved mail…",
            (Self::Reindex, _) => "Reindexing mail…",
        }
    }

    fn success(self) -> &'static str {
        match self {
            Self::Sync => "Mail synchronized",
            Self::ApplyMoves(_) => "Pending moves applied",
            Self::Reindex => "Mailbox refreshed",
        }
    }
}

struct ActiveMaintenance {
    task: Maintenance,
    return_to: Option<&'static str>,
    reindexing: bool,
}

struct ActiveFiling {
    folder: String,
    skip_on_back: Option<Mode>,
    reindexing: bool,
}

enum MailSelection {
    Message(String),
    Threads {
        query: String,
        threads: Vec<String>,
        include_excluded: bool,
    },
}

enum TagTargets {
    Selected(MailSelection),
    LastInThread { query: String, thread: String },
}

enum TagOperation {
    Stage(TagToggle<'static>),
    Toggle(TagToggle<'static>),
    Unread,
    ClearReviewTag(&'static str),
}

struct TagJob {
    view: Mailbox,
    operation: TagOperation,
    targets: TagTargets,
    advance: Option<TriageAdvance>,
}

pub struct TriageAdvance {
    mailbox_revision: u64,
    thread: String,
    message: Option<String>,
}

impl MailSelection {
    fn resolve(self, backend: &Backend) -> Result<BTreeSet<String>> {
        let mut ids = BTreeSet::new();
        match self {
            Self::Message(id) => {
                ids.insert(id);
            }
            Self::Threads {
                query,
                threads,
                include_excluded,
            } => {
                for thread in threads {
                    ids.extend(
                        backend
                            .message_ids(&format!("({query}) AND {thread}"), include_excluded)?,
                    );
                }
            }
        }
        ensure!(!ids.is_empty(), "no matching messages");
        Ok(ids)
    }
}

#[derive(Clone, Copy)]
enum DraftWrite {
    Send(Folder),
    Postpone(Folder),
}

impl DraftWrite {
    fn running(self) -> &'static str {
        match self {
            Self::Send(_) => "Message delivery is still running",
            Self::Postpone(_) => "Draft save is still running",
        }
    }

    fn index_failure(self) -> &'static str {
        match self {
            Self::Send(_) => "Message sent but reindexing failed",
            Self::Postpone(_) => "Draft saved, but reindexing failed",
        }
    }
}

struct ActiveDraftWrite {
    account: usize,
    task: DraftWrite,
    success: &'static str,
    reindexing: bool,
    close_error: Option<anyhow::Error>,
}

impl ActiveDraftWrite {
    fn label(&self) -> &'static str {
        match (self.task, self.reindexing) {
            (DraftWrite::Send(_), false) => "Sending message…",
            (DraftWrite::Send(_), true) => "Indexing sent mail…",
            (DraftWrite::Postpone(_), false) => "Saving draft…",
            (DraftWrite::Postpone(_), true) => "Reindexing mail…",
        }
    }
}

enum External {
    Edit(EditorJob),
    MessageCommand(Vec<String>, Vec<u8>),
    OpenPath(PathBuf),
    OpenUrl(String),
}

type Continuation = fn(&mut App) -> Result<()>;

#[derive(Default)]
struct PaneSizes {
    primary: Option<(u16, u16)>,
    detail: Option<(u16, u16)>,
}

pub struct App {
    config: Arc<Config>,
    loader: Loader<(String, bool), Vec<Row>>,
    reader: Loader<ReadRequest, ReaderResult>,
    outgoing_files: Loader<PathBuf, OutgoingAttachment>,
    writes: Sender<MailWrite>,
    write_results: Receiver<WriteResult>,
    active_maintenance: Option<ActiveMaintenance>,
    active_filing: Option<ActiveFiling>,
    active_draft_write: Option<ActiveDraftWrite>,
    active_export: Option<&'static str>,
    write_notice: Option<String>,
    deferred_reads: BTreeSet<String>,
    marking_read: BTreeSet<String>,
    pending_tags: usize,
    pending_write: Option<Action>,
    pending: Option<PendingMailbox>,
    pending_read: Option<PendingRead>,
    pending_attachment: Option<u64>,
    mailboxes: Vec<Mailbox>,
    mailbox: usize,
    mode: Mode,
    previous: Vec<Mode>,
    rows: Vec<Row>,
    rows_complete: bool,
    selected: usize,
    messages: Vec<Message>,
    decoded_messages: BTreeMap<usize, Option<Arc<String>>>,
    attachments: Vec<Attachment>,
    attachment: usize,
    draft_attachment: usize,
    compose_scroll: ScrollPosition,
    attachment_preview: Option<Arc<String>>,
    text_preview: TextPreview,
    links: Vec<String>,
    link: usize,
    preview_dirs: Vec<tempfile::TempDir>,
    message: usize,
    scroll: ScrollPosition,
    raw_pager: Option<Arc<String>>,
    first_body_page: Option<FirstBodyPage>,
    thread_scroll: Option<usize>,
    reading_layout: usize,
    reader_closed: bool,
    revision: u64,
    mailbox_revision: u64,
    chooser: usize,
    chooser_filter: String,
    filing_sources: Vec<operations::MaildirSource>,
    sidebar: bool,
    limit: String,
    status: String,
    prefix: Vec<Key>,
    tagged: BTreeSet<String>,
    target_tagged: bool,
    prompt: Option<(PromptId, String)>,
    draft: Option<DraftSession>,
    read_only: bool,
    quitting: bool,
    external: Option<External>,
    continuations: VecDeque<Continuation>,
    width: u16,
    height: u16,
    pane_sizes: Option<PaneSizes>,
}

impl App {
    pub fn new(config: Config, read_only: bool, query: Option<String>) -> Result<Self> {
        let config = Arc::new(config);
        let backend = Backend::new(config.notmuch_config.clone());
        let search = backend.clone();
        let loader = Loader::stream(
            "carta-mailbox-loader",
            move |(query, include_excluded): (String, bool), cancel, publish| {
                search.stream_rows(&query, include_excluded, &cancel, publish)
            },
        );
        let read_backend = backend.clone();
        let reader_config = config.clone();
        let reader = Loader::start("carta-message-loader", move |request, cancel| {
            let backend = read_backend.with_cancel(cancel.clone());
            let discover = || {
                reader_config
                    .mail_root
                    .as_deref()
                    .map_or_else(Vec::new, |root| {
                        folders::discover_until(root, || cancel.is_cancelled())
                    })
            };
            match request {
                ReadRequest::Thread(request) => {
                    read_thread_headers(&backend, request).map(ReaderResult::Headers)
                }
                ReadRequest::Message {
                    input,
                    viewport: (width, height),
                } => {
                    let (message, cleaned) = match input {
                        MessageInput::Read { view, id, files } => {
                            let message = read_body(&backend, &reader_config, &view, &id, &files)?;
                            ensure!(!cancel.is_cancelled(), "cancelled");
                            let cleaned = terminal::clean_body_while(&message.body, || {
                                !cancel.is_cancelled()
                            })?
                            .map(Arc::new);
                            (message, cleaned)
                        }
                        MessageInput::Rewrap { message, cleaned } => (message, cleaned),
                    };
                    let text = cleaned.as_deref().unwrap_or(&message.body);
                    let page =
                        prepare_viewport(terminal::WrappedText::new(width), text, height, &cancel)?;
                    Ok(ReaderResult::Body {
                        message,
                        cleaned,
                        page,
                    })
                }
                ReadRequest::Attachment { source, output } => match output {
                    AttachmentOutput::Preview(AttachmentFormat::Calendar) => source
                        .read(&backend, &reader_config)
                        .and_then(|bytes| crate::calendar::preview(&bytes))
                        .map(ReaderResult::Preview)
                        .context("Could not preview calendar invitation"),
                    AttachmentOutput::Viewer(filename) => {
                        let bytes = source
                            .read(&backend, &reader_config)
                            .context("Could not open attachment")?;
                        stage_attachment(&filename, &bytes, &cancel)
                    }
                },
                ReadRequest::DraftAttachment { name, bytes } => {
                    stage_attachment(&name, &bytes, &cancel)
                }
                ReadRequest::List { view, source, kind } => {
                    let id = source.resolve(&backend)?;
                    let file = message_file(&backend, &reader_config, &view, &id)?;
                    let copy = file.as_ref().map(|(index, path)| (*index, path.as_path()));
                    match kind {
                        MessageList::Attachments => backend
                            .attachments(&id, copy)
                            .map(ReaderResult::Attachments),
                        MessageList::Links => backend.links(&id, copy).map(ReaderResult::Links),
                    }
                }
                ReadRequest::FilingSources { view, selection } => {
                    let sources =
                        prepare_filing_sources(&backend, &reader_config, &view, selection)?;
                    Ok(ReaderResult::FilingSources {
                        sources,
                        folders: discover(),
                    })
                }
                ReadRequest::Draft(request) => {
                    prepare_message_draft(&backend, &reader_config, &cancel, request)
                        .map(Box::new)
                        .map(ReaderResult::Draft)
                }
                ReadRequest::Editor(preparation) => {
                    preparation.stage(&cancel).map(ReaderResult::Editor)
                }
                ReadRequest::RawPager {
                    input,
                    viewport: (width, height),
                } => {
                    let text = match input {
                        RawInput::Read(source) => {
                            let bytes = source.read(&backend, &reader_config)?;
                            ensure!(!cancel.is_cancelled(), "cancelled");
                            Arc::new(String::from_utf8(bytes).unwrap_or_else(|error| {
                                String::from_utf8_lossy(error.as_bytes()).into_owned()
                            }))
                        }
                        RawInput::Rewrap(text) => text,
                    };
                    let page = prepare_viewport(
                        terminal::WrappedText::raw(width),
                        &text,
                        height,
                        &cancel,
                    )?;
                    Ok(ReaderResult::RawPager { text, page })
                }
                ReadRequest::MessageCommand(source) => source
                    .read(&backend, &reader_config)
                    .map(ReaderResult::MessageCommand),
                ReadRequest::DiscoverFolders => Ok(ReaderResult::Folders(discover())),
            }
        });
        let outgoing_files = Loader::start("carta-outgoing-attachment", |path: PathBuf, cancel| {
            read_outgoing_attachment(&path, &cancel)
        });
        let (writes, jobs) = channel::unbounded();
        let (finished, write_results) = channel::unbounded();
        let writer = backend.clone();
        let write_config = config.clone();
        thread::Builder::new()
            .name("carta-mail-writer".into())
            .spawn(move || {
                while let Ok(job) = jobs.recv_blocking() {
                    let result = match job {
                        MailWrite::MarkRead(id) => {
                            let result = writer.mark_read(&id);
                            WriteResult::MarkedRead { id, result }
                        }
                        MailWrite::UpdateTags(mut job) => {
                            let mut changes = BTreeMap::new();
                            let advance = job.advance.take();
                            let result = run_tag_job(&writer, &write_config, job, &mut changes);
                            WriteResult::TagsUpdated {
                                advance,
                                changes,
                                result,
                            }
                        }
                        MailWrite::Maintain(task) => WriteResult::MaintenanceFinished(
                            run_maintenance(task, &writer, &write_config, &finished),
                        ),
                        MailWrite::File {
                            folder,
                            discovered,
                            mut sources,
                        } => {
                            let result = run_filing(
                                &writer,
                                &write_config,
                                &folder,
                                discovered,
                                &mut sources,
                                &finished,
                            );
                            WriteResult::FilingFinished {
                                remaining: sources,
                                result,
                            }
                        }
                        MailWrite::WriteDraft { mut draft, task } => {
                            match write_draft(task, &mut draft, &write_config) {
                                Ok(warning) => {
                                    let _ = finished.try_send(WriteResult::DraftWriteReindexing);
                                    WriteResult::DraftWritten {
                                        indexed: writer.reindex(),
                                        warning,
                                    }
                                }
                                Err(error) => WriteResult::DraftWriteFailed { draft, error },
                            }
                        }
                        MailWrite::Export { source, path } => {
                            let result = source
                                .read(&writer, &write_config)
                                .and_then(|bytes| save_private(&path, &bytes))
                                .with_context(|| format!("Could not save {}", path.display()));
                            WriteResult::ExportFinished { path, result }
                        }
                    };
                    if finished.try_send(result).is_err() {
                        break;
                    }
                }
            })?;
        let mut mailboxes = mailboxes(&config);
        let mailbox = if let Some(query) = query {
            mailboxes.push(Mailbox {
                id: String::new(),
                title: "Search".into(),
                query,
                account: None,
                folder: None,
                physical: None,
                discovered: false,
                review: None,
            });
            mailboxes.len() - 1
        } else {
            mailboxes
                .iter()
                .position(|view| view.id == generated::INITIAL_VIEW)
                .context("the initial view is unavailable")?
        };
        let mut app = Self {
            config,
            loader,
            reader,
            outgoing_files,
            writes,
            write_results,
            active_maintenance: None,
            active_filing: None,
            active_draft_write: None,
            active_export: None,
            write_notice: None,
            deferred_reads: BTreeSet::new(),
            marking_read: BTreeSet::new(),
            pending_tags: 0,
            pending_write: None,
            pending: None,
            pending_read: None,
            pending_attachment: None,
            mailboxes,
            mailbox,
            mode: generated::INITIAL_MODE,
            previous: Vec::new(),
            rows: Vec::new(),
            rows_complete: true,
            selected: 0,
            messages: Vec::new(),
            decoded_messages: BTreeMap::new(),
            attachments: Vec::new(),
            attachment: 0,
            draft_attachment: 0,
            compose_scroll: ScrollPosition::Start(0),
            attachment_preview: None,
            text_preview: TextPreview::new(),
            links: Vec::new(),
            link: 0,
            preview_dirs: Vec::new(),
            message: 0,
            scroll: ScrollPosition::Start(0),
            raw_pager: None,
            first_body_page: None,
            thread_scroll: None,
            reading_layout: 0,
            reader_closed: false,
            revision: 0,
            mailbox_revision: 0,
            chooser: 0,
            chooser_filter: String::new(),
            filing_sources: Vec::new(),
            sidebar: false,
            limit: String::new(),
            status: String::new(),
            prefix: Vec::new(),
            tagged: BTreeSet::new(),
            target_tagged: false,
            prompt: None,
            draft: None,
            read_only,
            quitting: false,
            external: None,
            continuations: VecDeque::new(),
            width: 80,
            height: 24,
            pane_sizes: None,
        };
        app.refresh()?;
        generated::enter_screen(&mut app, generated::INITIAL_MODE)?;
        Ok(app)
    }

    pub fn enable_workspace(&mut self) {
        self.pane_sizes = Some(PaneSizes::default());
    }

    fn resize_pane(&mut self, pane: PointerPane, width: u16, height: u16) -> AppUpdate {
        let Some(sizes) = &mut self.pane_sizes else {
            return AppUpdate::Keep;
        };
        let previous = match pane {
            PointerPane::Primary => &mut sizes.primary,
            PointerPane::Detail => &mut sizes.detail,
            PointerPane::Sidebar => return AppUpdate::Keep,
        };
        let size = (width > 0 && height > 0).then_some((width, height));
        if std::mem::replace(previous, size) == size {
            return AppUpdate::Keep;
        }
        self.terminal_update()
    }

    pub fn update(&mut self, input: Input) -> AppUpdate {
        let result = match input {
            Input::Resize(width, height) => {
                self.width = width;
                self.height = height;
                Ok(())
            }
            Input::PaneResize(pane, width, height) => return self.resize_pane(pane, width, height),
            Input::ReaderClosed => {
                self.reader_closed = true;
                Ok(())
            }
            Input::Key(event) => self.handle_key(event),
            Input::Paste(paste) => {
                let Some((_, text)) = &mut self.prompt else {
                    return AppUpdate::Keep;
                };
                text.extend(paste.chars().filter(|ch| !ch.is_control()));
                Ok(())
            }
            Input::Pointer(event)
                if self.prompt.is_some()
                    || (matches!(event.action, PointerAction::Click(_))
                        && event.revision != self.revision) =>
            {
                return AppUpdate::Keep;
            }
            Input::Pointer(event) => self.handle_pointer(event),
            Input::Tick
                if self.prompt.is_none()
                    && self.prefix.is_empty()
                    && self.pending.is_none()
                    && self.pending_read.is_none()
                    && self.pending_attachment.is_none()
                    && self.active_maintenance.is_none()
                    && self.active_filing.is_none()
                    && self.active_draft_write.is_none()
                    && self.pending_tags == 0
                    && self.marking_read.is_empty() =>
            {
                generated::tick(self, self.mode)
            }
            Input::Tick => Ok(()),
        };
        if let Err(error) = result {
            self.status = format!("{error:#}");
        }
        self.terminal_update()
    }

    fn terminal_update(&mut self) -> AppUpdate {
        if self.quitting {
            AppUpdate::Exit
        } else if self.external.is_some() {
            AppUpdate::Suspend
        } else {
            self.revision = self.revision.wrapping_add(1);
            AppUpdate::Redraw
        }
    }

    pub fn mailbox_results(&self) -> smol::channel::Receiver<LoadResult<Vec<Row>>> {
        self.loader.results()
    }

    pub fn mailbox_loaded(&mut self, result: LoadResult<Vec<Row>>) -> AppUpdate {
        if self.pending.as_ref().map(|request| request.ticket) != Some(result.ticket) {
            return AppUpdate::Keep;
        }
        let mut request = self.pending.take().expect("active mailbox request");
        let already_showing = matches!(request.output, MailboxOutput::Showing);
        match result
            .result
            .and_then(|rows| self.receive_mailbox_rows(&mut request, rows, result.complete))
        {
            Ok(redraw) => {
                let notice = if result.complete {
                    request.loaded_notice
                } else {
                    self.pending = Some(request);
                    None
                };
                if let Some(notice) = notice {
                    self.write_notice = Some(notice.into());
                }
                if !redraw && notice.is_none() {
                    return AppUpdate::Keep;
                }
            }
            Err(error) => {
                self.loader.cancel();
                if request.loaded_notice.is_some() {
                    self.write_notice = Some(format!(
                        "Index updated, but the mailbox could not be refreshed: {error:#}"
                    ));
                } else {
                    self.status = format!("{error:#}");
                }
            }
        }
        if already_showing {
            AppUpdate::Redraw
        } else {
            self.terminal_update()
        }
    }

    pub fn reader_results(&self) -> smol::channel::Receiver<LoadResult<ReaderResult>> {
        self.reader.results()
    }

    pub fn outgoing_attachment_results(&self) -> Receiver<LoadResult<OutgoingAttachment>> {
        self.outgoing_files.results()
    }

    pub fn text_preview_results(&self) -> Receiver<PreviewResult> {
        self.text_preview.results()
    }

    pub fn text_preview_loaded(&mut self, result: PreviewResult) -> AppUpdate {
        match self.text_preview.loaded(result) {
            Ok(false) => AppUpdate::Keep,
            Ok(true) => {
                if let Some(viewport) = self.text_preview.viewport() {
                    self.scroll = viewport.scroll;
                }
                self.terminal_update()
            }
            Err(error) => {
                self.status = format!("Could not wrap text: {error:#}");
                self.terminal_update()
            }
        }
    }

    pub fn text_preview_worker_stopped(&mut self) -> AppUpdate {
        self.text_preview.clear();
        if matches!(
            generated::screen(self.mode).1,
            Content::Draft | Content::Message | Content::Preview
        ) {
            self.terminal_update()
        } else {
            AppUpdate::Keep
        }
    }

    pub fn outgoing_attachment_loaded(
        &mut self,
        result: LoadResult<OutgoingAttachment>,
    ) -> AppUpdate {
        if self.pending_attachment != Some(result.ticket) {
            return AppUpdate::Keep;
        }
        self.pending_attachment = None;
        let installed = result.result.and_then(|file| {
            self.draft
                .as_mut()
                .context("no draft")?
                .add_attachment(file)
        });
        if installed.is_ok() {
            self.status.clear();
        }
        self.resume(installed);
        self.terminal_update()
    }

    pub fn outgoing_attachment_worker_stopped(&mut self) -> AppUpdate {
        if self.pending_attachment.take().is_none() {
            return AppUpdate::Keep;
        }
        self.resume(Err(anyhow::anyhow!("Outgoing attachment worker stopped")));
        self.terminal_update()
    }

    pub fn reader_loaded(&mut self, result: LoadResult<ReaderResult>) -> AppUpdate {
        let Some(pending) = self.pending_read.as_ref() else {
            return AppUpdate::Keep;
        };
        if pending.ticket != result.ticket {
            return AppUpdate::Keep;
        }
        let mut pending = self.pending_read.take().expect("active reader request");
        let install = result.result.and_then(|loaded| match loaded {
            ReaderResult::Headers(mut messages) => {
                for message in &mut messages {
                    pending.apply_tags(message);
                }
                pending.tag_changes.clear();
                let ReadTarget::Thread(thread) = &mut pending.target else {
                    anyhow::bail!("received thread headers for a message request");
                };
                let selected = messages
                    .iter()
                    .position(|message| message.tags.iter().any(|tag| tag == thread.prefer_tag))
                    .unwrap_or(messages.len() - 1);
                pending.ticket =
                    self.preview_thread(thread, ThreadHeaders { messages, selected })?;
                Ok(false)
            }
            ReaderResult::Body {
                mut message,
                cleaned,
                page,
            } => {
                let viewport = self.body_viewport();
                if viewport.0 != page.width || viewport.1 > page.prepared_rows {
                    pending.ticket = self.reader.request(ReadRequest::Message {
                        input: MessageInput::Rewrap { message, cleaned },
                        viewport,
                    })?;
                    return Ok(false);
                }
                pending.apply_tags(&mut message);
                self.install_message(&mut pending.target, message, cleaned)?;
                self.first_body_page = Some(page);
                Ok(true)
            }
            ReaderResult::Preview(text) => {
                let ReadTarget::Preview(mode) = pending.target else {
                    anyhow::bail!("received an attachment preview for a message request");
                };
                self.attachment_preview = Some(Arc::new(text));
                self.enter(mode)?;
                Ok(true)
            }
            ReaderResult::OpenAttachment { directory, path } => {
                ensure!(
                    matches!(pending.target, ReadTarget::OpenAttachment),
                    "received unexpected attachment file"
                );
                self.preview_dirs.push(directory);
                self.external = Some(External::OpenPath(path));
                Ok(true)
            }
            ReaderResult::Attachments(parts) => {
                ensure!(
                    matches!(pending.target, ReadTarget::List(MessageList::Attachments)),
                    "received unexpected attachments"
                );
                self.attachments = parts;
                self.attachment = 0;
                Ok(true)
            }
            ReaderResult::Links(links) => {
                ensure!(
                    matches!(pending.target, ReadTarget::List(MessageList::Links)),
                    "received unexpected links"
                );
                self.links = links;
                self.link = 0;
                Ok(true)
            }
            ReaderResult::FilingSources { sources, folders } => {
                ensure!(
                    matches!(pending.target, ReadTarget::FilingSources),
                    "received filing sources for an unrelated reader request"
                );
                self.filing_sources = sources;
                self.install_discovered_folders(folders);
                Ok(true)
            }
            ReaderResult::Folders(folders) => {
                ensure!(
                    matches!(pending.target, ReadTarget::Folders),
                    "received folders for an unrelated reader request"
                );
                self.install_discovered_folders(folders);
                Ok(true)
            }
            ReaderResult::Draft(draft) => {
                ensure!(
                    matches!(pending.target, ReadTarget::Draft),
                    "received an unexpected draft"
                );
                ensure!(self.draft.is_none(), "a draft is already open");
                self.draft = Some(*draft);
                Ok(true)
            }
            ReaderResult::Editor(job) => {
                ensure!(
                    matches!(pending.target, ReadTarget::Editor),
                    "received an unexpected editor buffer"
                );
                self.external = Some(External::Edit(job));
                Ok(true)
            }
            ReaderResult::RawPager { text, page } => {
                ensure!(
                    matches!(pending.target, ReadTarget::RawPager),
                    "received unexpected raw message"
                );
                let viewport = self.raw_viewport();
                if viewport.0 != page.width || viewport.1 > page.prepared_rows {
                    pending.ticket = self.reader.request(ReadRequest::RawPager {
                        input: RawInput::Rewrap(text),
                        viewport,
                    })?;
                    return Ok(false);
                }
                self.text_preview.clear();
                self.raw_pager = Some(text);
                self.first_body_page = Some(page);
                self.scroll = ScrollPosition::Start(0);
                Ok(true)
            }
            ReaderResult::MessageCommand(bytes) => {
                let ReadTarget::MessageCommand(command) = pending.target else {
                    anyhow::bail!("received a message for an unrelated command");
                };
                self.external = Some(External::MessageCommand(
                    command.command(&self.config).to_vec(),
                    bytes,
                ));
                Ok(true)
            }
        });
        if matches!(install, Ok(false)) {
            self.pending_read = Some(pending);
            return self.terminal_update();
        }
        if install.is_ok() {
            self.status.clear();
            if matches!(pending.target, ReadTarget::List(MessageList::Links))
                && self.links.is_empty()
            {
                self.status = "No links found".into();
            }
        } else {
            self.close_uncommitted_reader(&pending.target);
        }
        self.resume(install.map(|_| ()));
        self.terminal_update()
    }

    fn preview_thread(
        &mut self,
        pending: &mut PendingThread,
        headers: ThreadHeaders,
    ) -> Result<u64> {
        let message = &headers.messages[headers.selected];
        let ticket = self.request_body(message.id.clone(), message.files.clone())?;
        pending.preview = Some(headers);
        Ok(ticket)
    }

    fn install_message(
        &mut self,
        target: &mut ReadTarget,
        message: Message,
        cleaned: Option<Arc<String>>,
    ) -> Result<()> {
        match target {
            ReadTarget::Thread(target) => {
                let row = target
                    .locate(&self.rows)
                    .context("thread is no longer in this mailbox")?;
                let mut preview = target
                    .preview
                    .take()
                    .context("thread headers are missing")?;
                let current = &mut preview.messages[preview.selected];
                ensure!(
                    current.id == message.id,
                    "selected message changed while loading"
                );
                *current = message;
                self.selected = row;
                self.messages = preview.messages;
                self.decoded_messages = BTreeMap::from([(preview.selected, cleaned)]);
                self.select_message(preview.selected);
            }
            ReadTarget::Message { position, id } => {
                let current = self
                    .messages
                    .get_mut(*position)
                    .context("message is no longer in this thread")?;
                ensure!(
                    current.id == *id && message.id == *id,
                    "selected message changed while loading"
                );
                *current = message;
                self.decoded_messages.insert(*position, cleaned);
                self.select_message(*position);
            }
            ReadTarget::Preview(_)
            | ReadTarget::OpenAttachment
            | ReadTarget::List(_)
            | ReadTarget::FilingSources
            | ReadTarget::Draft
            | ReadTarget::Editor
            | ReadTarget::RawPager
            | ReadTarget::MessageCommand(_)
            | ReadTarget::Folders => {
                anyhow::bail!("received a body for a different reader request")
            }
        }
        Ok(())
    }

    fn select_message(&mut self, position: usize) {
        self.text_preview.clear();
        self.message = position;
        self.raw_pager = None;
        self.first_body_page = None;
        self.scroll = ScrollPosition::Start(0);
    }

    pub fn write_results(&self) -> Receiver<WriteResult> {
        self.write_results.clone()
    }

    pub fn write_finished(&mut self, result: WriteResult) -> AppUpdate {
        match result {
            WriteResult::MarkedRead { id, result } => self.read_mark_finished(&id, result),
            WriteResult::TagsUpdated {
                advance,
                changes,
                result,
            } => self.tags_finished(advance, changes, result),
            WriteResult::MaintenanceReindexing => {
                if let Some(maintenance) = &mut self.active_maintenance {
                    maintenance.reindexing = true;
                }
            }
            WriteResult::MaintenanceFinished(result) => self.maintenance_finished(result),
            WriteResult::FilingReindexing => {
                if let Some(filing) = &mut self.active_filing {
                    filing.reindexing = true;
                }
            }
            WriteResult::FilingFinished { remaining, result } => {
                self.filing_finished(remaining, result)
            }
            WriteResult::DraftWriteReindexing => self.draft_write_reindexing(),
            WriteResult::DraftWritten { indexed, warning } => {
                self.draft_write_finished(indexed, warning)
            }
            WriteResult::DraftWriteFailed { draft, error } => {
                self.active_draft_write = None;
                self.draft = Some(*draft);
                let _ = self.flush_deferred_reads();
                self.write_notice = Some(format!("{error:#}"));
            }
            WriteResult::ExportFinished { path, result } => {
                self.active_export = None;
                self.write_notice = Some(match result {
                    Ok(()) => format!("Saved {}", path.display()),
                    Err(error) => format!("{error:#}"),
                });
            }
        }
        self.terminal_update()
    }

    fn read_mark_finished(&mut self, id: &str, result: Result<()>) {
        self.marking_read.remove(id);
        match result {
            Ok(()) => {
                self.apply_tag_changes(BTreeMap::from([(id.into(), TagDelta::remove("unread"))]))
            }
            Err(error) => self.status = format!("Could not mark message read: {error:#}"),
        }
        self.resume_pending_write();
    }

    fn tags_finished(
        &mut self,
        advance: Option<TriageAdvance>,
        changes: BTreeMap<String, TagDelta>,
        result: Result<()>,
    ) {
        self.pending_tags -= 1;
        let added = changes.values().any(TagDelta::adds_tag);
        self.apply_tag_changes(changes);
        let advanced = if result.is_ok()
            && added
            && let Some(advance) = advance
        {
            self.advance_after_triage(advance)
                .context("Could not advance after updating tags")
        } else {
            Ok(())
        };
        let refreshed = if self.pending_tags == 0 {
            self.refresh_open_mailbox()
                .context("Could not refresh mailbox after updating tags")
        } else {
            Ok(())
        };
        if let Err(error) = result
            .context("Could not update tags")
            .and(advanced)
            .and(refreshed)
        {
            self.write_notice = Some(format!("{error:#}"));
        }
        self.resume_pending_write();
    }

    fn advance_after_triage(&mut self, advance: TriageAdvance) -> Result<()> {
        if self.mailbox_revision != advance.mailbox_revision
            || self.selected_thread().ok() != Some(advance.thread.as_str())
            || self
                .pending
                .as_ref()
                .is_some_and(|request| request.switch || request.limit != self.limit)
            || self.pending_read.is_some()
            || self.pending_write.is_some()
            || self.prompt.is_some()
        {
            return Ok(());
        }
        match (self.mode, advance.message) {
            (Mode::Index, None) => self.move_cursor(1),
            (Mode::Pager, Some(id)) if self.current_message().is_ok_and(|msg| msg.id == id) => {
                if self.message + 1 < self.messages.len() {
                    self.change_message(1)?;
                } else if self.selected + 1 < self.rows.len() {
                    self.open_thread("unread", Mode::Pager, 1)?;
                } else {
                    return Ok(());
                }
                self.after(Self::mark_current_read)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_tag_changes(&mut self, changes: BTreeMap<String, TagDelta>) {
        let apply = |messages: &mut [Message]| {
            for message in messages {
                if let Some(change) = changes.get(&message.id) {
                    change.apply_to(&mut message.tags);
                }
            }
        };
        apply(&mut self.messages);
        if let Some(pending) = &mut self.pending_read {
            match &mut pending.target {
                ReadTarget::Thread(thread) => {
                    if let Some(preview) = &mut thread.preview {
                        apply(&mut preview.messages);
                    }
                    for (id, change) in changes {
                        pending.tag_changes.entry(id).or_default().push(change);
                    }
                }
                ReadTarget::Message { id, .. } => {
                    for (key, change) in changes {
                        if &key == id {
                            pending.tag_changes.entry(key).or_default().push(change);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn resume_pending_write(&mut self) {
        if self.marking_read.is_empty()
            && self.pending_tags == 0
            && let Some(action) = self.pending_write.take()
        {
            self.status.clear();
            let result = self.act(action);
            self.resume(result);
        }
    }

    fn handle_key(&mut self, event: KeyEvent) -> Result<()> {
        self.write_notice = None;
        if self.prompt.is_some() {
            return self.prompt_key(event);
        }
        let Some(key) = key(&event) else {
            return Ok(());
        };
        if key == Key::Escape && !self.prefix.is_empty() {
            self.prefix.clear();
            return Ok(());
        }
        self.prefix.push(key);
        let route = generated::binding(self.mode, &self.prefix);
        match route {
            Lookup::Bound { run, repeat } => {
                self.prefix.clear();
                if event.kind == KeyEventKind::Repeat && !repeat {
                    return Ok(());
                }
                self.status.clear();
                run(self)?;
            }
            Lookup::Missing => {
                if self.prefix.len() > 1 {
                    self.status = "Unknown key sequence".into();
                }
                self.prefix.clear();
            }
            Lookup::Prefix => {}
        }
        Ok(())
    }

    fn handle_pointer(&mut self, pointer: Pointer) -> Result<()> {
        let pane = match pointer.pane {
            PointerPane::Primary => MousePane::Primary,
            PointerPane::Detail => MousePane::Detail,
            PointerPane::Sidebar => MousePane::Sidebar,
        };
        let Some(binding) = generated::pointer_binding(self.mode, pane) else {
            return Ok(());
        };
        let clicked_thread = match (&pointer.action, binding.click) {
            (
                PointerAction::ThreadClick {
                    row,
                    id,
                    mode,
                    mailbox_revision,
                },
                Some(ClickTarget::Thread),
            ) if *mode == self.mode && *mailbox_revision == self.mailbox_revision => {
                let Some(index) = self
                    .visible_thread_index(*row)
                    .filter(|&index| self.rows[index].id == *id)
                else {
                    return Ok(());
                };
                Some(index)
            }
            (PointerAction::ThreadClick { .. }, _) => return Ok(()),
            (PointerAction::Click(row), Some(ClickTarget::Thread)) => {
                self.visible_thread_index(*row)
            }
            _ => None,
        };
        self.write_notice = None;
        if let Some(maintenance) = &mut self.active_maintenance {
            maintenance.return_to = None;
        }
        if matches!(
            pointer.action,
            PointerAction::Click(_) | PointerAction::ThreadClick { .. }
        ) {
            self.cancel_pending_write();
        }
        if let Some(index) = clicked_thread {
            let committed = self.selected;
            let in_reader = self.mode == Mode::Pager;
            self.selected = index;
            let opened = (binding.run)(self);
            if in_reader {
                self.selected = committed;
            }
            return opened;
        }
        match pointer.action {
            PointerAction::Click(row) => match binding.click {
                Some(ClickTarget::Selection) => {
                    let content = generated::screen(self.mode).1;
                    if content == Content::Attachments {
                        self.cancel_read();
                    }
                    let target = match content {
                        Content::Mailboxes | Content::Destinations => &mut self.chooser,
                        Content::Links => &mut self.link,
                        Content::Attachments => &mut self.attachment,
                        Content::DraftAttachments if row < self.draft_attachments().len() => {
                            self.select_draft_attachment(row);
                            return (binding.run)(self);
                        }
                        _ => return Ok(()),
                    };
                    *target = row;
                    (binding.run)(self)?;
                }
                Some(ClickTarget::Sidebar) if row < self.mailboxes.len() => self.switch(row)?,
                _ => {}
            },
            PointerAction::ThreadClick { .. } => unreachable!("thread click was already resolved"),
            PointerAction::Scroll(delta) => {
                let amount = delta.saturating_mul(3);
                match binding.wheel {
                    Some(WheelTarget::Primary) => {
                        let frame = self.frame_shell();
                        if self.has_thread_list(&frame) {
                            let (_, height) = self.primary_size(&frame);
                            let max = self.rows.len().saturating_sub(usize::from(height));
                            self.thread_scroll = Some(
                                self.thread_start(height)
                                    .saturating_add_signed(amount)
                                    .min(max),
                            );
                        } else {
                            if generated::screen(self.mode).1 == Content::Destinations {
                                self.cancel_pending_write();
                            }
                            self.move_cursor(amount);
                        }
                    }
                    Some(WheelTarget::Message) => self.scroll_message(amount),
                    None => {}
                }
            }
        }
        Ok(())
    }

    fn visible_thread_index(&self, row: usize) -> Option<usize> {
        let frame = self.frame_shell();
        if !self.has_thread_list(&frame) {
            return None;
        }
        let (_, height) = self.primary_size(&frame);
        if row >= usize::from(height) {
            return None;
        }
        let index = self.thread_start(height) + row;
        (index < self.rows.len()).then_some(index)
    }

    pub(crate) fn after(&mut self, next: Continuation) -> Result<()> {
        if self.external.is_some()
            || self.pending_read.is_some()
            || self.pending_write.is_some()
            || self.pending_attachment.is_some()
        {
            self.continuations.push_back(next);
            Ok(())
        } else {
            next(self)
        }
    }

    pub fn has_external(&self) -> bool {
        self.external.is_some()
    }

    pub(crate) fn act(&mut self, action: Action) -> Result<()> {
        ensure!(
            self.mailboxes[self.mailbox].review.is_none()
                || !matches!(
                    action,
                    Action::StageMove { .. }
                        | Action::ToggleTag(..)
                        | Action::ToggleUnread
                        | Action::ChooseDestination
                        | Action::FileMessages { .. }
                ),
            "This view is for inspection. Open the account Inbox to change marks or file mail"
        );
        if self.pending_tags != 0 && matches!(action, Action::Quit) {
            anyhow::bail!("Tag updates are running. Quit after they finish");
        }
        if self.active_filing.is_some() {
            if matches!(action, Action::FileMessages { .. }) {
                anyhow::bail!("Filing already running");
            }
            if matches!(action, Action::Quit) {
                anyhow::bail!("Filing is running. Quit after it finishes");
            }
            ensure!(
                !changes_mail(action),
                "Filing is running. Try again after it finishes"
            );
        }
        if let Some(write) = &self.active_draft_write {
            let running = write.task.running();
            if matches!(action, Action::Quit) {
                anyhow::bail!("{running}. Quit after it finishes");
            }
            ensure!(
                !changes_mail(action)
                    && !matches!(
                        action,
                        Action::PrepareDraft { .. }
                            | Action::Edit
                            | Action::OpenDraftAttachment
                            | Action::RemoveDraftAttachment
                            | Action::ClearDraft
                            | Action::Prompt(
                                PromptId::ConfirmSend
                                    | PromptId::ConfirmDiscard
                                    | PromptId::AttachFile
                                    | PromptId::RemoveAttachment
                            )
                    ),
                "{running}"
            );
        }
        if let Some(maintenance) = &mut self.active_maintenance {
            let running = maintenance.task.running();
            match (maintenance.task, action) {
                (Maintenance::Sync, Action::Sync { .. }) => {
                    anyhow::bail!("Mail sync already running")
                }
                (Maintenance::ApplyMoves(_), Action::ApplyMoves { .. }) => {
                    anyhow::bail!("Pending moves already running")
                }
                (Maintenance::Reindex, Action::Reindex) => {
                    anyhow::bail!("Mail indexing already running")
                }
                _ => {}
            }
            if matches!(action, Action::Quit) {
                anyhow::bail!("{running}. Quit after it finishes");
            }
            ensure!(
                !changes_mail(action),
                "{running}. Try again after it finishes"
            );
            if !matches!(action, Action::MarkRead) {
                maintenance.return_to = None;
            }
        }
        let moves_in_place = matches!(
            action,
            Action::Move(_) | Action::Page(_) | Action::First | Action::Last
        ) && matches!(
            generated::screen(self.mode).1,
            Content::Message | Content::Preview | Content::Draft | Content::DraftAttachments
        );
        if self.pending_write.is_some() {
            if matches!(action, Action::RawPager)
                && matches!(self.pending_write, Some(Action::RawPager))
            {
                self.cancel_pending_write();
                self.status = "Raw message load cancelled".into();
                return Ok(());
            }
            if matches!(action, Action::CancelLoad) {
                self.cancel_pending_write();
                self.status = "Queued operation cancelled".into();
                return Ok(());
            }
            if waits_for_read_mark(action) {
                anyhow::bail!("An operation is already waiting for Notmuch");
            }
            if !moves_in_place
                && !matches!(
                    action,
                    Action::OpenThread { .. } | Action::Sidebar | Action::CycleReadingLayout
                )
            {
                self.cancel_pending_write();
            }
        }
        if (self.pending_read.is_some() || self.pending_attachment.is_some()) && !moves_in_place {
            let attachment_pending = matches!(
                self.pending_target(),
                Some(ReadTarget::Preview(_) | ReadTarget::OpenAttachment)
            );
            match action {
                Action::CancelLoad
                | Action::OpenThread { .. }
                | Action::Message(_)
                | Action::Sidebar
                | Action::CycleReadingLayout => {}
                Action::PreviewAttachment { .. }
                | Action::OpenAttachment
                | Action::OpenDraftAttachment
                    if attachment_pending => {}
                Action::RemoveDraftAttachment | Action::Prompt(PromptId::AttachFile)
                    if attachment_pending && self.mode == Mode::DraftAttachments =>
                {
                    self.cancel_read();
                }
                Action::Screen(Mode::DraftAttachments) if self.pending_attachment.is_some() => {}
                Action::Back
                    if self.mode == Mode::DraftAttachments && self.pending_attachment.is_some() => {
                }
                Action::Attachments | Action::ShowLinks
                    if matches!(self.pending_target(), Some(ReadTarget::List(_))) => {}
                Action::PrepareDraft { .. }
                    if matches!(self.pending_target(), Some(ReadTarget::Draft)) => {}
                Action::RawPager | Action::OpenBrowser | Action::OpenMessage
                    if matches!(
                        self.pending_target(),
                        Some(ReadTarget::RawPager | ReadTarget::MessageCommand(_))
                    ) => {}
                Action::ChooseDestination
                    if matches!(self.pending_target(), Some(ReadTarget::FilingSources)) =>
                {
                    anyhow::bail!("Preparing messages to move… · Esc cancels");
                }
                Action::DiscoverFolders
                    if matches!(self.pending_target(), Some(ReadTarget::Folders)) =>
                {
                    anyhow::bail!("Searching for mailboxes… · Esc cancels");
                }
                Action::Move(_)
                | Action::Page(_)
                | Action::First
                | Action::Last
                | Action::Prompt(PromptId::SaveAttachment)
                    if attachment_pending =>
                {
                    self.cancel_read();
                }
                Action::Back => {
                    if self.cancel_read() {
                        return Ok(());
                    }
                }
                Action::Quit
                | Action::View(_)
                | Action::AccountFolder(..)
                | Action::CycleView(_)
                | Action::OpenMailbox
                | Action::DiscoverFolders
                | Action::Screen(_) => {
                    self.cancel_read();
                }
                Action::Move(_) | Action::Page(_) | Action::First | Action::Last
                    if self.mode == Mode::Index =>
                {
                    self.cancel_read();
                }
                _ if self.pending_attachment.is_some() => {
                    anyhow::bail!("Wait for the attachment to load or press Esc");
                }
                _ if matches!(self.pending_target(), Some(ReadTarget::Editor)) => {
                    anyhow::bail!("Wait for the editor to be ready or press Esc");
                }
                _ => anyhow::bail!("Wait for the selected message to load or press Esc"),
            }
        }
        if self.pending.as_ref().is_some_and(|request| request.switch)
            && !matches!(
                action,
                Action::CancelLoad
                    | Action::View(_)
                    | Action::AccountFolder(_, _)
                    | Action::CycleView(_)
                    | Action::OpenMailbox
                    | Action::Sidebar
                    | Action::CycleReadingLayout
            )
        {
            self.loader.cancel();
            self.pending = None;
        }
        if (!self.marking_read.is_empty() && waits_for_read_mark(action))
            || (self.pending_tags != 0 && waits_for_tag_updates(action))
        {
            if self.pending.take().is_some() {
                self.loader.cancel();
            }
            self.pending_write = Some(action);
            return Ok(());
        }
        match action {
            Action::Move(amount) => self.move_cursor(amount),
            Action::Page(amount) => {
                let frame = self.frame_shell();
                let (_, height) = if generated::screen(self.mode).1 == Content::Message {
                    self.message_size(&frame)
                } else {
                    self.primary_size(&frame)
                };
                self.move_cursor(amount * height as isize);
            }
            Action::First => self.move_cursor(isize::MIN),
            Action::Last => self.move_cursor(isize::MAX),
            Action::OpenThread {
                prefer_tag,
                target,
                step,
            } => self.open_thread(prefer_tag, target, step)?,
            Action::OpenMailbox => self.open_mailbox()?,
            Action::Message(by) => self.change_message(by)?,
            Action::Back => self.back()?,
            Action::Quit => {
                ensure!(
                    self.active_export.is_none(),
                    "File save is still running. Quit after it finishes"
                );
                ensure!(
                    self.draft.is_none(),
                    "open compose to send, postpone, or discard the retained draft"
                );
                self.quitting = true;
            }
            Action::View(id) => self.switch_view(id)?,
            Action::AccountFolder(account, folder) => {
                let index = self
                    .mailboxes
                    .iter()
                    .position(|view| view.account == Some(account) && view.folder == Some(folder))
                    .context("configured account mailbox is unavailable")?;
                self.switch(index)?;
            }
            Action::CycleView(amount) => {
                let current = self
                    .pending
                    .as_ref()
                    .filter(|request| request.switch)
                    .and_then(|request| {
                        self.mailboxes.iter().position(|view| *view == request.view)
                    })
                    .unwrap_or(self.mailbox);
                let index = (current as isize + amount).rem_euclid(self.mailboxes.len() as isize);
                self.switch(index as usize)?;
            }
            Action::Screen(mode) => self.enter(mode)?,
            Action::DiscoverFolders => {
                let ticket = self.reader.request(ReadRequest::DiscoverFolders)?;
                self.pending_read = Some(PendingRead::new(ticket, ReadTarget::Folders));
            }
            Action::PrepareChooser { select_current } => {
                self.chooser_filter.clear();
                self.chooser = if select_current { self.mailbox } else { 0 };
            }
            Action::Sidebar => self.sidebar = !self.sidebar,
            Action::CycleReadingLayout => {
                self.reader_closed = false;
                self.reading_layout = (self.reading_layout + 1) % generated::READING_LAYOUTS.len();
                self.scroll = ScrollPosition::Start(0);
                self.status = match generated::READING_LAYOUTS[self.reading_layout] {
                    ReadingLayout::Adaptive { .. } => "Adaptive reading pane",
                    ReadingLayout::Right(_) => "Reading pane on the right",
                    ReadingLayout::Bottom(_) => "Reading pane below the index",
                    ReadingLayout::Full => "Full-screen reader",
                }
                .into();
            }
            Action::Prompt(id) => {
                let (_, initial) = generated::prompt(id);
                let input = match initial {
                    PromptInitial::Empty => String::new(),
                    PromptInitial::CurrentLimit => self.limit.clone(),
                    PromptInitial::AttachmentFilename => self
                        .attachments
                        .get(self.attachment)
                        .map(|attachment| safe_basename(&attachment.name))
                        .context("no attachment selected")?,
                };
                self.prompt = Some((id, input));
            }
            Action::TagThread => {
                let id = self.selected_thread()?.to_string();
                if !self.tagged.remove(&id) {
                    self.tagged.insert(id);
                }
            }
            Action::TargetTagged => {
                ensure!(!self.tagged.is_empty(), "select a thread with x first");
                self.target_tagged = true;
                self.status = format!(
                    "Next triage command applies to {} selected threads",
                    self.tagged.len()
                );
            }
            Action::ToggleTag(tag, remove) => {
                self.queue_triage(TagOperation::Toggle(TagToggle { tag, remove }))?;
            }
            Action::ClearReviewTag => {
                let Some(Review::Tag(tag)) = self.mailboxes[self.mailbox].review else {
                    anyhow::bail!("Open a tag review to clear its flag");
                };
                self.queue_triage(TagOperation::ClearReviewTag(tag))?;
            }
            Action::StageMove { tag, remove } => {
                self.queue_triage(TagOperation::Stage(TagToggle { tag, remove }))?;
            }
            Action::MarkRead => self.mark_current_read()?,
            Action::ToggleUnread => self.queue_triage(TagOperation::Unread)?,
            Action::Attachments => self.load_message_list(MessageList::Attachments)?,
            Action::OpenAttachment => {
                let (source, attachment) = self.selected_attachment()?;
                let output = AttachmentOutput::Viewer(attachment.name.clone());
                self.request_read(
                    ReadRequest::Attachment { source, output },
                    ReadTarget::OpenAttachment,
                )?;
            }
            Action::PreviewAttachment { format, target } => {
                let (source, _) = self.selected_attachment()?;
                self.request_read(
                    ReadRequest::Attachment {
                        source,
                        output: AttachmentOutput::Preview(format),
                    },
                    ReadTarget::Preview(target),
                )?;
            }
            Action::ShowLinks => self.load_message_list(MessageList::Links)?,
            Action::OpenLink => {
                let link = self.links.get(self.link).context("no link selected")?;
                self.external = Some(External::OpenUrl(link.clone()));
            }
            Action::RawPager => self.toggle_raw_pager()?,
            Action::Reindex => {
                self.start_maintenance(Maintenance::Reindex, None)?;
            }
            Action::CancelLoad => {
                if self.pending_attachment.is_some() {
                    self.cancel_attachment();
                    self.status = "Outgoing attachment load cancelled".into();
                } else if self.pending_read.is_some() {
                    self.status = match self.pending_target() {
                        Some(ReadTarget::List(kind)) => kind.cancelled(),
                        Some(ReadTarget::Preview(_)) => "Calendar preview cancelled",
                        Some(ReadTarget::OpenAttachment) => "Attachment open cancelled",
                        Some(ReadTarget::Draft) => "Draft preparation cancelled",
                        Some(ReadTarget::Editor) => "Editor preparation cancelled",
                        Some(ReadTarget::RawPager) => "Raw message load cancelled",
                        Some(ReadTarget::MessageCommand(command)) => command.cancelled(),
                        Some(ReadTarget::FilingSources) => "Filing preparation cancelled",
                        Some(ReadTarget::Folders) => "Mailbox discovery cancelled",
                        _ => "Message load cancelled",
                    }
                    .into();
                    self.cancel_read();
                } else {
                    self.loader.cancel();
                    self.pending = None;
                    self.status = "Mailbox load cancelled".into();
                }
            }
            Action::Refresh => self.refresh()?,
            Action::ApplyMoves { routes, idle_view } => {
                self.start_maintenance(Maintenance::ApplyMoves(routes), Some(idle_view))?;
            }
            Action::ChooseDestination => self.choose_destination()?,
            Action::FileMessages { skip_on_back } => self.start_filing(skip_on_back)?,
            Action::Sync { idle_view } => {
                self.start_maintenance(Maintenance::Sync, Some(idle_view))?
            }
            Action::PrepareDraft { source, sender } => self.prepare_draft(source, sender)?,
            Action::Edit => self.edit()?,
            Action::OpenDraftAttachment => {
                let attachment = self
                    .draft_attachments()
                    .get(self.draft_attachment)
                    .context("No attachment selected")?;
                self.request_read(
                    ReadRequest::DraftAttachment {
                        name: attachment.name.clone(),
                        bytes: attachment.bytes.clone(),
                    },
                    ReadTarget::OpenAttachment,
                )?;
            }
            Action::RemoveDraftAttachment => {
                ensure!(
                    !self.draft_attachments().is_empty(),
                    "No attachment selected"
                );
                self.remove_draft_attachment(self.draft_attachment)?;
            }
            Action::Postpone { folder, success } => {
                self.start_draft_write(DraftWrite::Postpone(folder), success)?
            }
            Action::ClearDraft => self.draft = None,
            Action::Status(message) => self.status = message.into(),
            Action::Send { sent_copy, success } => {
                self.start_draft_write(DraftWrite::Send(sent_copy), success)?
            }
            Action::OpenBrowser => self.open_message_with(MessageCommand::Browser)?,
            Action::OpenMessage => {
                let command = if self.config.open_command.is_empty() {
                    MessageCommand::Browser
                } else {
                    MessageCommand::Open
                };
                self.open_message_with(command)?;
            }
        }
        Ok(())
    }

    fn writable(&self) -> Result<()> {
        ensure!(!self.read_only, "Carta is running in read-only mode");
        Ok(())
    }

    fn cancel_pending_write(&mut self) {
        if self.pending_write.take().is_some() {
            self.continuations.clear();
        }
    }

    fn mark_current_read(&mut self) -> Result<()> {
        if self.read_only
            || self.mode != Mode::Pager
            || self.mailboxes[self.mailbox].review.is_some()
        {
            return Ok(());
        }
        let message = self.current_message()?;
        if message.tags.iter().any(|tag| tag == "unread")
            && !self.marking_read.contains(&message.id)
        {
            let id = message.id.clone();
            if self.active_maintenance.is_some()
                || self.active_filing.is_some()
                || self.active_draft_write.is_some()
            {
                self.deferred_reads.insert(id);
            } else {
                self.queue_read_mark(id)?;
            }
        }
        Ok(())
    }

    fn queue_read_mark(&mut self, id: String) -> Result<()> {
        self.writes
            .try_send(MailWrite::MarkRead(id.clone()))
            .context("read-state worker stopped")?;
        self.marking_read.insert(id);
        Ok(())
    }

    fn flush_deferred_reads(&mut self) -> Result<()> {
        std::mem::take(&mut self.deferred_reads)
            .into_iter()
            .try_for_each(|id| self.queue_read_mark(id))
    }

    fn start_maintenance(
        &mut self,
        task: Maintenance,
        idle_view: Option<&'static str>,
    ) -> Result<()> {
        self.writable()?;
        ensure!(
            !matches!(task, Maintenance::Sync) || !self.config.sync_command.is_empty(),
            "configure sync_command first"
        );
        self.writes
            .try_send(MailWrite::Maintain(task))
            .context("mail writer stopped")?;
        self.active_maintenance = Some(ActiveMaintenance {
            task,
            return_to: idle_view,
            reindexing: false,
        });
        Ok(())
    }

    fn maintenance_finished(&mut self, result: Result<()>) {
        let Some(maintenance) = self.active_maintenance.take() else {
            return;
        };
        let reads = self.flush_deferred_reads();
        let refresh = if result.is_ok() {
            match maintenance.return_to {
                Some(id) => self.switch_view(id),
                None => self.refresh_open_mailbox(),
            }
        } else if matches!(maintenance.task, Maintenance::ApplyMoves(_)) {
            self.refresh_open_mailbox()
        } else {
            Ok(())
        };
        let success = maintenance.task.success();
        let result = result
            .and(refresh.context("Index updated, but the mailbox could not be refreshed"))
            .and(reads.with_context(|| format!("{success} but read state could not be queued")));
        if result.is_ok()
            && matches!(maintenance.task, Maintenance::Reindex)
            && let Some(request) = &mut self.pending
        {
            request.loaded_notice = Some(success);
            return;
        }
        self.write_notice = Some(match result {
            Ok(()) => success.into(),
            Err(error) => format!("{error:#}"),
        });
    }

    fn refresh_open_mailbox(&mut self) -> Result<()> {
        if let Some(request) = &self.pending {
            let index = self
                .mailboxes
                .iter()
                .position(|view| view == &request.view)
                .context("requested mailbox is no longer available")?;
            return self.request_mailbox(index, request.limit.clone(), request.switch);
        }
        self.refresh()
    }

    fn cancel_pending_limit(&mut self) {
        if self
            .pending
            .as_ref()
            .is_some_and(|request| request.limit != self.limit)
        {
            self.loader.cancel();
            self.pending = None;
        }
    }

    fn start_draft_write(&mut self, task: DraftWrite, success: &'static str) -> Result<()> {
        self.writable()?;
        let draft = self.draft.take().context("no draft")?;
        let account = draft.account;
        if let Err(error) = self.writes.try_send(MailWrite::WriteDraft {
            draft: Box::new(draft),
            task,
        }) {
            let MailWrite::WriteDraft { draft, .. } = error.into_inner() else {
                unreachable!()
            };
            self.draft = Some(*draft);
            anyhow::bail!("mail writer stopped. Draft retained");
        }
        self.active_draft_write = Some(ActiveDraftWrite {
            account,
            task,
            success,
            reindexing: false,
            close_error: None,
        });
        Ok(())
    }

    fn draft_write_reindexing(&mut self) {
        let Some(write) = &mut self.active_draft_write else {
            return;
        };
        write.reindexing = true;
        if matches!(write.task, DraftWrite::Postpone(_)) {
            let close_error = self.leave_finished_draft().err();
            if let Some(write) = &mut self.active_draft_write {
                write.close_error = close_error;
            }
        }
    }

    fn leave_finished_draft(&mut self) -> Result<()> {
        let leave = if self.mode == Mode::Compose {
            self.back()
        } else {
            Ok(())
        };
        self.previous.retain(|mode| *mode != Mode::Compose);
        leave
    }

    fn draft_write_finished(&mut self, indexed: Result<()>, warning: Option<anyhow::Error>) {
        let Some(write) = self.active_draft_write.take() else {
            return;
        };
        let leave = if matches!(write.task, DraftWrite::Send(_)) {
            self.leave_finished_draft()
        } else {
            write.close_error.map_or(Ok(()), Err)
        };
        let reads = self.flush_deferred_reads();
        let result = indexed
            .context(write.task.index_failure())
            .and(leave.with_context(|| format!("{} but could not leave Compose", write.success)))
            .and_then(|()| {
                self.refresh_open_mailbox().with_context(|| {
                    format!("{} but the mailbox could not be refreshed", write.success)
                })
            })
            .and(
                reads.with_context(|| {
                    format!("{} but read state could not be queued", write.success)
                }),
            );
        self.write_notice = Some(match (warning, result) {
            (Some(warning), Ok(())) => format!("{warning:#}"),
            (Some(warning), Err(error)) => format!("{warning:#} · {error:#}"),
            (None, Err(error)) => format!("{error:#}"),
            (None, Ok(())) => write.success.into(),
        });
    }

    fn query(&self) -> String {
        mailbox_query(&self.mailboxes[self.mailbox], &self.limit)
    }

    fn thread_request(&self, thread: String) -> ThreadRequest {
        ThreadRequest {
            query: self.query(),
            thread,
            include_excluded: self.mailboxes[self.mailbox].includes_excluded(),
        }
    }

    fn request_mailbox(&mut self, index: usize, limit: String, switch: bool) -> Result<()> {
        let view = self.mailboxes[index].clone();
        let ticket = self
            .loader
            .request((mailbox_query(&view, &limit), view.includes_excluded()))?;
        let output = if switch || self.rows.is_empty() {
            MailboxOutput::Awaiting
        } else {
            MailboxOutput::Replacing(Vec::new())
        };
        self.pending = Some(PendingMailbox {
            ticket,
            view,
            limit,
            switch,
            output,
            loaded_notice: None,
        });
        Ok(())
    }

    fn refresh(&mut self) -> Result<()> {
        let limit = self
            .pending
            .as_ref()
            .filter(|request| !request.switch)
            .map_or(&self.limit, |request| &request.limit)
            .clone();
        self.request_mailbox(self.mailbox, limit, false)
    }

    fn switch(&mut self, index: usize) -> Result<()> {
        self.cancel_read();
        self.request_mailbox(index, String::new(), true)
    }

    fn switch_view(&mut self, id: &str) -> Result<()> {
        let index = self
            .mailboxes
            .iter()
            .position(|view| view.id == id)
            .with_context(|| format!("mailbox {id} is unavailable"))?;
        self.switch(index)
    }

    fn cancel_read(&mut self) -> bool {
        self.cancel_attachment();
        if let Some(pending) = self.pending_read.take() {
            self.reader.cancel();
            self.continuations.clear();
            self.close_uncommitted_reader(&pending.target)
        } else {
            false
        }
    }

    fn cancel_attachment(&mut self) {
        if self.pending_attachment.take().is_some() {
            self.outgoing_files.cancel();
            self.continuations.clear();
        }
    }

    fn close_uncommitted_reader(&mut self, target: &ReadTarget) -> bool {
        if matches!(target, ReadTarget::Thread(thread) if thread.opened) {
            self.mode = self
                .previous
                .pop()
                .expect("opening reader pushed its parent");
            true
        } else {
            false
        }
    }

    fn receive_mailbox_rows(
        &mut self,
        request: &mut PendingMailbox,
        rows: Vec<Row>,
        complete: bool,
    ) -> Result<bool> {
        match &mut request.output {
            MailboxOutput::Awaiting => {
                self.install_mailbox(request, rows)?;
                request.switch = false;
                request.output = MailboxOutput::Showing;
            }
            MailboxOutput::Showing => self.rows.extend(rows),
            MailboxOutput::Replacing(staged) => {
                staged.extend(rows);
                if !complete {
                    return Ok(false);
                }
                let rows = std::mem::take(staged);
                self.install_mailbox(request, rows)?;
            }
        }
        self.rows_complete = complete;
        Ok(true)
    }

    fn install_mailbox(&mut self, request: &PendingMailbox, rows: Vec<Row>) -> Result<()> {
        if request.switch {
            let index = self
                .mailboxes
                .iter()
                .position(|view| *view == request.view)
                .context("requested mailbox is no longer available")?;
            self.cancel_pending_write();
            self.cancel_read();
            self.mailbox_revision = self.mailbox_revision.wrapping_add(1);
            self.mailbox = index;
            self.rows = rows;
            self.selected = 0;
            self.thread_scroll = None;
            self.limit.clone_from(&request.limit);
            self.tagged.clear();
            self.target_tagged = false;
            self.prefix.clear();
            self.previous.clear();
            self.mode = generated::INITIAL_MODE;
            self.scroll = ScrollPosition::Start(0);
            return generated::enter_screen(self, self.mode);
        }

        let selected = self.rows.get(self.selected).map(|row| row.id.clone());
        let limit_changed = request.limit != self.limit;
        if limit_changed {
            self.mailbox_revision = self.mailbox_revision.wrapping_add(1);
        }
        if limit_changed
            || selected
                .as_ref()
                .is_some_and(|id| !rows.iter().any(|row| &row.id == id))
        {
            self.cancel_pending_write();
        }
        self.rows = rows;
        self.limit.clone_from(&request.limit);
        self.selected = selected
            .and_then(|id| self.rows.iter().position(|row| row.id == id))
            .unwrap_or_else(|| self.selected.min(self.rows.len().saturating_sub(1)));
        if !self.tagged.is_empty() {
            let remaining = self
                .rows
                .iter()
                .filter(|row| self.tagged.contains(&row.id))
                .map(|row| row.id.clone())
                .collect();
            self.tagged = remaining;
        }
        Ok(())
    }

    fn selected_thread(&self) -> Result<&str> {
        Ok(&self
            .rows
            .get(self.selected)
            .context("no thread selected")?
            .id)
    }

    fn current_message(&self) -> Result<&Message> {
        self.messages
            .get(self.message)
            .context("no message selected")
    }

    fn raw_source(&self) -> Result<RawSource> {
        Ok(RawSource {
            view: self.mailboxes[self.mailbox].clone(),
            message: self.message_source()?,
        })
    }

    fn open_message_with(&mut self, command: MessageCommand) -> Result<()> {
        ensure!(
            !command.command(&self.config).is_empty(),
            "configure browser_command for raw message viewing"
        );
        let source = self.raw_source()?;
        if matches!(source.message, MessageSource::Thread(_)) {
            self.cancel_pending_limit();
        }
        self.request_read(
            ReadRequest::MessageCommand(source),
            ReadTarget::MessageCommand(command),
        )
    }

    fn toggle_raw_pager(&mut self) -> Result<()> {
        if self.raw_pager.take().is_some() {
            self.cancel_read();
            self.text_preview.clear();
            self.first_body_page = None;
            self.scroll = ScrollPosition::Start(0);
        } else if matches!(self.pending_target(), Some(ReadTarget::RawPager)) {
            self.cancel_read();
            self.status = "Raw message load cancelled".into();
        } else {
            let input = RawInput::Read(self.raw_source()?);
            self.request_read(
                ReadRequest::RawPager {
                    input,
                    viewport: self.raw_viewport(),
                },
                ReadTarget::RawPager,
            )?;
        }
        Ok(())
    }

    fn selected_attachment(&self) -> Result<(AttachmentSource, &Attachment)> {
        let attached = self
            .attachments
            .get(self.attachment)
            .context("no attachment selected")?;
        Ok((
            AttachmentSource {
                view: self.mailboxes[self.mailbox].clone(),
                message: self.current_message()?.id.clone(),
                part: attached.part,
            },
            attached,
        ))
    }

    fn request_read(&mut self, request: ReadRequest, target: ReadTarget) -> Result<()> {
        let ticket = self.reader.request(request)?;
        self.cancel_attachment();
        if self.pending_read.is_some() {
            self.continuations.clear();
        }
        self.pending_read = Some(PendingRead::new(ticket, target));
        Ok(())
    }

    fn load_message_list(&mut self, kind: MessageList) -> Result<()> {
        let source = if matches!(kind, MessageList::Attachments) {
            MessageSource::Message(self.current_message()?.id.clone())
        } else {
            let source = self.message_source()?;
            if matches!(source, MessageSource::Thread(_)) {
                self.cancel_pending_limit();
            }
            source
        };
        self.request_read(
            ReadRequest::List {
                view: self.mailboxes[self.mailbox].clone(),
                source,
                kind,
            },
            ReadTarget::List(kind),
        )
    }

    fn message_source(&self) -> Result<MessageSource> {
        if self.mode == Mode::Pager {
            Ok(MessageSource::Message(self.current_message()?.id.clone()))
        } else {
            Ok(MessageSource::Thread(
                self.thread_request(self.selected_thread()?.to_owned()),
            ))
        }
    }

    pub(crate) fn matches(&self, condition: Condition) -> bool {
        match condition {
            Condition::WritableFolder(folder) => {
                !self.read_only && self.mailboxes[self.mailbox].folder == Some(folder)
            }
            Condition::HasDraft => self.draft.is_some(),
            Condition::LoadingMailbox => {
                self.pending.is_some()
                    || self.pending_read.is_some()
                    || self.pending_write.is_some()
                    || self.pending_attachment.is_some()
            }
            Condition::SplitReader => {
                self.mode == Mode::Pager
                    && generated::screen(self.mode).1 == Content::Message
                    && !self.showing_raw()
                    && self.split_message("", Vec::new()).is_some()
            }
            Condition::TagReview => {
                matches!(self.mailboxes[self.mailbox].review, Some(Review::Tag(_)))
            }
            Condition::AttachmentMime(mime) => self
                .attachments
                .get(self.attachment)
                .is_some_and(|part| part.kind.eq_ignore_ascii_case(mime)),
        }
    }

    fn open_mailbox(&mut self) -> Result<()> {
        let index = self
            .chooser_mailboxes(false)
            .nth(self.chooser)
            .map(|(index, _)| index)
            .context("no mailbox matches this filter")?;
        self.switch(index)
    }

    fn open_thread(&mut self, prefer_tag: &'static str, target: Mode, step: isize) -> Result<()> {
        let row = if step == 0 {
            self.selected
        } else {
            let from = self.displayed_thread();
            from.checked_add_signed(step)
                .filter(|&row| row < self.rows.len())
                .context(if step < 0 {
                    "First thread"
                } else {
                    "Last thread"
                })?
        };
        let id = self.rows.get(row).context("no thread selected")?.id.clone();
        self.cancel_pending_write();
        let entering = self.mode != target;
        let opened = entering
            || matches!(self.pending_target(), Some(ReadTarget::Thread(thread)) if thread.opened);
        self.cancel_pending_limit();
        let ticket = self
            .reader
            .request(ReadRequest::Thread(self.thread_request(id.clone())))?;
        self.cancel_attachment();
        self.continuations.clear();
        self.thread_scroll = None;
        self.status.clear();
        self.pending_read = Some(PendingRead::new(
            ticket,
            ReadTarget::Thread(PendingThread {
                row,
                id,
                prefer_tag,
                preview: None,
                opened,
            }),
        ));
        if entering {
            self.enter(target)?;
        }
        Ok(())
    }

    fn change_message(&mut self, step: isize) -> Result<()> {
        let (messages, from, staging_thread) = match self.pending_target() {
            Some(ReadTarget::Thread(thread)) => {
                let preview = thread
                    .preview
                    .as_ref()
                    .context("Wait for the selected thread headers or press Esc")?;
                (&preview.messages, preview.selected, true)
            }
            Some(ReadTarget::Message { position, .. }) => (&self.messages, *position, false),
            _ => (&self.messages, self.message, false),
        };
        let position = from
            .checked_add_signed(step)
            .filter(|&position| position < messages.len())
            .context(if step < 0 {
                "First message"
            } else {
                "Last message"
            })?;
        let message = &messages[position];
        if !staging_thread
            && self.decoded_messages.contains_key(&position)
            && message.files.len() <= 1
        {
            self.cancel_read();
            self.select_message(position);
            return Ok(());
        }
        let id = message.id.clone();
        let ticket = self.request_body(id.clone(), message.files.clone())?;
        self.cancel_attachment();
        self.continuations.clear();
        if let Some(PendingRead {
            ticket: active,
            target: ReadTarget::Thread(thread),
            tag_changes,
        }) = &mut self.pending_read
        {
            thread.preview.as_mut().expect("preview headers").selected = position;
            *active = ticket;
            tag_changes.clear();
        } else {
            self.pending_read = Some(PendingRead::new(
                ticket,
                ReadTarget::Message { position, id },
            ));
        }
        Ok(())
    }

    fn pending_target(&self) -> Option<&ReadTarget> {
        self.pending_read.as_ref().map(|pending| &pending.target)
    }

    fn message_loading(&self) -> bool {
        matches!(
            self.pending_target(),
            Some(ReadTarget::Thread(_) | ReadTarget::Message { .. })
        )
    }

    fn request_body(&mut self, id: String, files: Vec<PathBuf>) -> Result<u64> {
        self.reader.request(ReadRequest::Message {
            input: MessageInput::Read {
                view: self.mailboxes[self.mailbox].clone(),
                id,
                files,
            },
            viewport: self.body_viewport(),
        })
    }

    fn body_viewport(&self) -> (u16, u16) {
        let width = self.split_message("", Vec::new()).map_or_else(
            || terminal::content_width(self.width, self.sidebar) as u16,
            |split| self.split_size(&split).0,
        );
        (width, self.height)
    }

    fn raw_viewport(&self) -> (u16, u16) {
        (
            terminal::content_width(self.width, self.sidebar) as u16,
            self.height,
        )
    }

    fn enter(&mut self, mode: Mode) -> Result<()> {
        if mode == Mode::Pager {
            self.reader_closed = false;
        }
        if mode == Mode::DraftAttachments {
            ensure!(self.draft.is_some(), "No draft to manage");
            self.draft_attachment = 0;
            self.compose_scroll = self.scroll;
        }
        self.text_preview.clear();
        self.previous.push(self.mode);
        self.mode = mode;
        self.scroll = ScrollPosition::Start(0);
        generated::enter_screen(self, mode)
    }

    fn install_discovered_folders(&mut self, folders: Vec<String>) {
        let active = &self.mailboxes[self.mailbox];
        let (id, path, discovered) = (
            active.id.clone(),
            active.physical.clone(),
            active.discovered,
        );
        let is_active = |view: &Mailbox| {
            view.id == id && view.physical == path && view.discovered == discovered
        };
        self.mailboxes
            .retain(|view| !view.discovered || is_active(view));
        append_discovered(&self.config, &mut self.mailboxes, folders);
        self.mailbox = self
            .mailboxes
            .iter()
            .position(is_active)
            .expect("active mailbox retained");
    }

    fn back(&mut self) -> Result<()> {
        let Some(previous) = self.previous.pop() else {
            return Ok(());
        };
        let from = std::mem::replace(&mut self.mode, previous);
        self.text_preview.clear();
        if generated::screen(from).1 == Content::Preview {
            self.attachment_preview = None;
        }
        if from == Mode::FileTo {
            self.filing_sources.clear();
        }
        self.scroll = if from == Mode::DraftAttachments && previous == Mode::Compose {
            self.compose_scroll
        } else {
            ScrollPosition::Start(0)
        };
        generated::go_back(self, from, previous)
    }

    fn move_cursor(&mut self, by: isize) {
        let content = generated::screen(self.mode).1;
        if content == Content::Draft {
            if self.draft.is_some() && !matches!(self.pending_target(), Some(ReadTarget::Editor)) {
                let (width, height) = self.primary_size(&self.frame_shell());
                self.scroll = self
                    .text_preview
                    .clamp_scroll(width, height, self.scroll.shift(by));
            }
            return;
        }
        if matches!(content, Content::Message | Content::Preview) {
            self.scroll_message(by);
            return;
        }
        if content == Content::DraftAttachments {
            let index = self
                .draft_attachment
                .saturating_add_signed(by)
                .min(self.draft_attachments().len().saturating_sub(1));
            self.select_draft_attachment(index);
            return;
        }
        if content == Content::Attachments {
            self.cancel_read();
        }
        if content == Content::Threads {
            self.thread_scroll = None;
        }
        let chooser_length = if matches!(content, Content::Mailboxes | Content::Destinations) {
            self.chooser_mailboxes(content == Content::Destinations)
                .count()
        } else {
            0
        };
        let (cursor, length) = match content {
            Content::Threads => (&mut self.selected, self.rows.len()),
            Content::Mailboxes | Content::Destinations => (&mut self.chooser, chooser_length),
            Content::Attachments => (&mut self.attachment, self.attachments.len()),
            Content::Links => (&mut self.link, self.links.len()),
            _ => {
                let (width, height) = self.primary_size(&self.frame_shell());
                let limit = self
                    .text_lines(width)
                    .len()
                    .saturating_sub(usize::from(height));
                self.scroll = match self.scroll.shift(by) {
                    ScrollPosition::Start(offset) => ScrollPosition::Start(offset.min(limit)),
                    ScrollPosition::End(distance) => {
                        ScrollPosition::Start(limit.saturating_sub(distance))
                    }
                };
                return;
            }
        };
        *cursor = cursor
            .saturating_add_signed(by)
            .min(length.saturating_sub(1));
    }

    fn mail_selection(&mut self) -> Result<MailSelection> {
        let threads = if std::mem::take(&mut self.target_tagged) {
            self.tagged.iter().cloned().collect()
        } else if self.mode == Mode::Pager {
            return Ok(MailSelection::Message(self.current_message()?.id.clone()));
        } else {
            vec![self.selected_thread()?.to_owned()]
        };
        Ok(MailSelection::Threads {
            query: self.query(),
            threads,
            include_excluded: self.mailboxes[self.mailbox].includes_excluded(),
        })
    }

    fn selected_inbox(&self) -> Option<&str> {
        physical_inbox(&self.mailboxes[self.mailbox], &self.config)
    }

    fn queue_triage(&mut self, operation: TagOperation) -> Result<()> {
        self.writable()?;
        let view = &self.mailboxes[self.mailbox];
        if matches!(operation, TagOperation::Stage(_)) {
            ensure!(
                (view.physical.is_none() && view.folder.is_none_or(|role| role == Folder::Inbox))
                    || self.selected_inbox().is_some(),
                "stage moves from an Inbox, or use l to move the selected file"
            );
        }
        let view = view.clone();
        let advance_on_add = !self.target_tagged
            && matches!(operation, TagOperation::Stage(_) | TagOperation::Toggle(_));
        let targets = if matches!(operation, TagOperation::Unread)
            && self.mode != Mode::Pager
            && !self.target_tagged
        {
            TagTargets::LastInThread {
                query: self.query(),
                thread: self.selected_thread()?.to_owned(),
            }
        } else {
            TagTargets::Selected(self.mail_selection()?)
        };
        let advance = self
            .selected_thread()
            .ok()
            .filter(|_| advance_on_add)
            .map(|thread| TriageAdvance {
                mailbox_revision: self.mailbox_revision,
                thread: thread.to_owned(),
                message: match &targets {
                    TagTargets::Selected(MailSelection::Message(id)) => Some(id.clone()),
                    _ => None,
                },
            });
        self.writes
            .try_send(MailWrite::UpdateTags(TagJob {
                view,
                operation,
                targets,
                advance,
            }))
            .context("mail writer stopped")?;
        self.pending_tags += 1;
        Ok(())
    }

    fn visible_tag_badges<'a>(
        &'a self,
        tags: &'a [String],
    ) -> impl Iterator<Item = &'static TagBadge> + 'a {
        let inbox = self.selected_inbox();
        generated::tag_badges(self.mode)
            .iter()
            .filter(move |badge| {
                let selected = inbox.map(|inbox| mail_moves::scoped_tag(inbox, badge.tag));
                tags.iter().any(|tag| {
                    tag == badge.tag
                        || match &selected {
                            Some(scoped) => tag == scoped,
                            None => mail_moves::scoped_route(tag) == Some(badge.tag),
                        }
                })
            })
    }

    fn tag_badges(&self, tags: &[String]) -> String {
        let badges = self
            .visible_tag_badges(tags)
            .map(|badge| badge.label)
            .collect::<Vec<_>>();
        if badges.is_empty() {
            String::new()
        } else {
            format!("  [{}]", badges.join(", "))
        }
    }

    fn chooser_mailboxes(&self, physical_only: bool) -> impl Iterator<Item = (usize, &Mailbox)> {
        self.mailboxes.iter().enumerate().filter(move |(_, view)| {
            (!physical_only || view.physical.is_some())
                && (self.chooser_filter.is_empty()
                    || view.title.to_lowercase().contains(&self.chooser_filter)
                    || view
                        .physical
                        .as_ref()
                        .is_some_and(|path| path.to_lowercase().contains(&self.chooser_filter)))
        })
    }

    fn choose_destination(&mut self) -> Result<()> {
        self.writable()?;
        ensure!(
            self.mailboxes.iter().any(|view| view.physical.is_some()),
            "configure physical account folders first"
        );
        let selection = self.mail_selection()?;
        let ticket = self.reader.request(ReadRequest::FilingSources {
            view: self.mailboxes[self.mailbox].clone(),
            selection,
        })?;
        self.filing_sources.clear();
        self.pending_read = Some(PendingRead::new(ticket, ReadTarget::FilingSources));
        Ok(())
    }

    fn start_filing(&mut self, skip_on_back: Option<Mode>) -> Result<()> {
        self.writable()?;
        ensure!(
            !self.filing_sources.is_empty(),
            "no messages selected for filing"
        );
        let (_, selected) = self
            .chooser_mailboxes(true)
            .nth(self.chooser)
            .context("choose a destination folder")?;
        let folder = selected
            .physical
            .clone()
            .context("choose a physical folder")?;
        let discovered = selected.discovered;
        let sources = std::mem::take(&mut self.filing_sources);
        if let Err(error) = self.writes.try_send(MailWrite::File {
            folder: folder.clone(),
            discovered,
            sources,
        }) {
            let MailWrite::File { sources, .. } = error.into_inner() else {
                unreachable!()
            };
            self.filing_sources = sources;
            anyhow::bail!("mail writer stopped");
        }
        self.active_filing = Some(ActiveFiling {
            folder,
            skip_on_back,
            reindexing: false,
        });
        Ok(())
    }

    fn filing_finished(&mut self, remaining: Vec<operations::MaildirSource>, result: Result<()>) {
        let Some(filing) = self.active_filing.take() else {
            return;
        };
        let mut leave = Ok(());
        if remaining.is_empty() {
            if self.mode == Mode::FileTo {
                if filing
                    .skip_on_back
                    .is_some_and(|mode| self.previous.last() == Some(&mode))
                {
                    self.previous.pop();
                }
                leave = self.back();
            }
            self.previous.retain(|mode| *mode != Mode::FileTo);
        } else if self.mode == Mode::FileTo || self.previous.contains(&Mode::FileTo) {
            self.filing_sources = remaining;
        }
        let reads = self.flush_deferred_reads();
        let refresh = self.refresh_open_mailbox();
        let result = result
            .and(leave.context("Could not close the folder picker"))
            .and(refresh.context("Could not refresh the mailbox after filing"))
            .and(reads.context("Could not queue read state after filing"));
        self.write_notice = Some(match result {
            Ok(()) => format!("Moved to {}", filing.folder),
            Err(error) => format!("{error:#}"),
        });
    }

    fn prompt_key(&mut self, event: KeyEvent) -> Result<()> {
        let Some((prompt, text)) = self.prompt.as_mut() else {
            return Ok(());
        };
        match (prompt, key(&event), event.code) {
            (_, Some(Key::Escape), _) => self.prompt = None,
            (_, Some(Key::Enter), _) => {
                let (prompt, text) = self.prompt.take().unwrap();
                generated::submit_prompt(self, prompt, text)?;
            }
            (_, _, KeyCode::Backspace) => {
                text.pop();
            }
            (_, Some(Key::Char(ch)), _) if !ch.is_control() => text.push(ch),
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn apply_text(&mut self, action: TextInput, value: String) -> Result<()> {
        match action {
            TextInput::SetLimit => {
                self.request_mailbox(self.mailbox, value.trim().into(), false)?;
            }
            TextInput::FilterMailboxes => {
                self.chooser_filter = value.trim().to_lowercase();
                self.chooser = 0;
            }
            kind @ (TextInput::SaveRaw | TextInput::SaveAttachment) => {
                ensure!(
                    self.active_export.is_none(),
                    "A file is already being saved"
                );
                let source = match kind {
                    TextInput::SaveRaw => ExportSource::Message(self.raw_source()?),
                    _ => ExportSource::Attachment(self.selected_attachment()?.0),
                };
                let saving = source.saving();
                self.writes
                    .try_send(MailWrite::Export {
                        source,
                        path: PathBuf::from(value),
                    })
                    .context("mail writer stopped")?;
                self.active_export = Some(saving);
            }
            TextInput::AttachFile => {
                self.writable()?;
                self.draft.as_ref().context("no draft")?.ensure_editable()?;
                self.cancel_read();
                self.pending_attachment = Some(self.outgoing_files.request(PathBuf::from(value))?);
            }
            TextInput::RemoveAttachment => {
                let index = value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .context("enter an attachment number from the draft")?;
                self.remove_draft_attachment(index)?;
            }
        }
        Ok(())
    }

    fn remove_draft_attachment(&mut self, index: usize) -> Result<()> {
        self.writable()?;
        let draft = self.draft.as_mut().context("no draft")?;
        let removed = draft.remove_attachment(index)?;
        self.draft_attachment = self
            .draft_attachment
            .min(draft.attachments().len().saturating_sub(1));
        self.status = format!("Removed attachment {}", one_line(&removed.name));
        Ok(())
    }

    fn prepare_draft(&mut self, source: DraftSource, senders: &'static [SenderRule]) -> Result<()> {
        self.writable()?;
        ensure!(
            self.draft.is_none(),
            "a draft is open. Send or postpone it first"
        );
        let view = self.mailboxes[self.mailbox].clone();
        if matches!(source, DraftSource::New) {
            self.cancel_read();
            let account = select_sender(&self.config, &view, senders, None)?;
            let sender = self.config.accounts[account].sender()?;
            self.draft = Some(DraftSession::new(
                account,
                crate::draft::new_message(&sender),
            ));
            return Ok(());
        }

        let message = if self.mode == Mode::Pager && !matches!(source, DraftSource::Stored(_)) {
            DraftMessage::Open(Box::new(self.current_message()?.clone()))
        } else {
            let thread = self.selected_thread()?.to_owned();
            self.cancel_pending_limit();
            DraftMessage::Thread(self.thread_request(thread))
        };
        self.request_read(
            ReadRequest::Draft(DraftRequest {
                view,
                message,
                source,
                senders,
            }),
            ReadTarget::Draft,
        )
    }

    fn edit(&mut self) -> Result<()> {
        let draft = self.draft.as_ref().context("no draft")?;
        let editor = self
            .config
            .editor
            .clone()
            .or_else(|| std::env::var("VISUAL").ok())
            .or_else(|| std::env::var("EDITOR").ok())
            .unwrap_or_else(|| "nvim".into());
        let preparation = draft.editor_preparation(editor)?;
        self.request_read(ReadRequest::Editor(preparation), ReadTarget::Editor)
    }

    pub fn run_external(&mut self) {
        self.run_external_with_editor(operations::run_command);
    }

    pub fn run_external_with_editor(
        &mut self,
        run: impl FnOnce(&mut std::process::Command) -> Result<()>,
    ) {
        let result = match self.external.take() {
            Some(External::OpenPath(path)) => operations::open_path(&path),
            Some(External::OpenUrl(url)) => operations::open_url(&url),
            Some(External::Edit(job)) => job.finish_with(run).map(|text| {
                if let Some(draft) = &mut self.draft {
                    draft.text = Arc::new(text);
                }
            }),
            Some(External::MessageCommand(command, raw)) => {
                let (program, args) = command.split_first().expect("validated message command");
                operations::pipe(program, args, &raw).map(|_| ())
            }
            None => Ok(()),
        };
        self.resume(result);
    }

    fn resume(&mut self, mut result: Result<()>) {
        while result.is_ok()
            && self.external.is_none()
            && self.pending_read.is_none()
            && self.pending_write.is_none()
            && self.pending_attachment.is_none()
        {
            let Some(next) = self.continuations.pop_front() else {
                break;
            };
            let later = std::mem::take(&mut self.continuations);
            result = next(self);
            self.continuations.extend(later);
        }
        if let Err(error) = result {
            self.continuations.clear();
            self.status = format!("{error:#}");
        }
    }

    fn message_metadata(&self) -> Vec<String> {
        let (messages, position) = match self.pending_target() {
            Some(ReadTarget::Thread(target)) => {
                let Some(preview) = &target.preview else {
                    return target.locate(&self.rows).map_or_else(Vec::new, |row| {
                        vec![format!("Subject: {}", one_line(&self.rows[row].subject))]
                    });
                };
                (&preview.messages, preview.selected)
            }
            Some(ReadTarget::Message { position, .. }) => (&self.messages, *position),
            Some(ReadTarget::Preview(_)) => return Vec::new(),
            _ => (&self.messages, self.message),
        };
        let Some(message) = messages.get(position) else {
            return Vec::new();
        };
        let position_label = format!("Message {}/{}", position + 1, messages.len());
        if self.message_loading() && message.files.len() > 1 {
            return vec![position_label];
        }
        generated::MESSAGE_COLUMNS
            .iter()
            .filter_map(|column| {
                let value = match column.field {
                    MessageField::Subject => format!(
                        "{}{}",
                        one_line(&message.subject),
                        self.tag_badges(&message.tags)
                    ),
                    MessageField::From => one_line(&message.from),
                    MessageField::To => one_line(&message.to),
                    MessageField::Cc => one_line(&message.cc),
                    MessageField::Date => one_line(&message.date),
                    MessageField::Position => position_label.clone(),
                    MessageField::Attachments if message.attachment_count != 0 => {
                        message.attachment_count.to_string()
                    }
                    MessageField::Attachments => return None,
                };
                if value.is_empty() {
                    None
                } else if column.label.is_empty() {
                    Some(value)
                } else {
                    Some(format!("{}: {value}", column.label))
                }
            })
            .collect()
    }

    fn visible_message(&mut self, content: Content, width: u16, height: u16) -> Vec<String> {
        if self.message_loading() {
            self.text_preview.clear();
            return vec!["Loading body…".into()];
        }
        if content == Content::Message
            && let ScrollPosition::Start(offset) = self.scroll
            && let Some((start, lines)) = self
                .first_body_page
                .as_ref()
                .and_then(|page| page.window(width, height, offset))
        {
            self.text_preview.cancel();
            self.scroll = ScrollPosition::Start(start);
            return lines;
        }
        let source = if content == Content::Preview {
            self.attachment_preview.clone().map(|text| (text, false))
        } else if let Some(text) = &self.raw_pager {
            Some((text.clone(), true))
        } else {
            self.decoded_messages
                .get(&self.message)
                .and_then(|cleaned| {
                    let message = self.messages.get(self.message)?;
                    Some((cleaned.as_ref().unwrap_or(&message.body).clone(), false))
                })
        };
        let Some((text, raw)) = source else {
            self.text_preview.clear();
            return Vec::new();
        };
        if let Err(error) = self
            .text_preview
            .request_text(&text, raw, width, height, self.scroll)
        {
            self.status = format!("Could not wrap text: {error:#}");
        }
        self.text_preview
            .viewport()
            .map_or_else(Vec::new, |page| page.lines.clone())
    }

    fn scroll_message(&mut self, amount: isize) {
        if self.message_loading() {
            return;
        }
        let (width, height) = self.message_size(&self.frame_shell());
        self.scroll = self
            .text_preview
            .clamp_scroll(width, height, self.scroll.shift(amount));
    }

    fn message_size(&self, frame: &Frame) -> (u16, u16) {
        if let Some(split) = &frame.split {
            self.split_size(split)
        } else {
            self.primary_size(frame)
        }
    }

    fn primary_size(&self, frame: &Frame) -> (u16, u16) {
        if let Some(sizes) = &self.pane_sizes {
            return terminal::primary_pane_body_size(
                sizes.primary.unwrap_or((self.width, self.height)),
                self.width,
                frame,
            );
        }
        terminal::primary_body_size(self.width, self.height, frame)
    }

    fn split_size(&self, split: &SplitPane) -> (u16, u16) {
        if let Some(size) = self.pane_sizes.as_ref().and_then(|sizes| sizes.detail) {
            return terminal::reader_pane_body_size(
                size,
                self.width,
                self.sidebar,
                self.prompt.is_some(),
                split,
            );
        }
        terminal::split_body_size(
            self.width,
            self.height,
            self.sidebar,
            self.prompt.is_some(),
            true,
            split,
        )
    }

    fn text_lines(&self, width: u16) -> Vec<String> {
        let text = match generated::screen(self.mode).1 {
            Content::Draft => self
                .active_draft_write
                .as_ref()
                .map_or_else(String::new, |write| write.label().into()),
            Content::Shortcuts => {
                let mode = self
                    .previous
                    .last()
                    .copied()
                    .unwrap_or(generated::INITIAL_MODE);
                generated::help(mode)
                    .iter()
                    .map(|(key, label)| format!("{key:>12}  {label}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            _ => String::new(),
        };
        text.split('\n')
            .flat_map(|line| terminal::wrap_line(line, usize::from(width)))
            .collect()
    }

    fn thread_start(&self, height: u16) -> usize {
        let height = usize::from(height);
        self.thread_scroll
            .unwrap_or_else(|| {
                self.displayed_thread()
                    .saturating_add(1)
                    .saturating_sub(height)
            })
            .min(self.rows.len().saturating_sub(height))
    }

    fn displayed_thread(&self) -> usize {
        match self.pending_target() {
            Some(ReadTarget::Thread(thread)) => thread.locate(&self.rows).unwrap_or(self.selected),
            _ => self.selected,
        }
    }

    fn showing_raw(&self) -> bool {
        self.raw_pager.is_some() && !self.message_loading()
    }

    fn has_thread_list(&self, frame: &Frame) -> bool {
        generated::screen(self.mode).1 == Content::Threads || frame.split.is_some()
    }

    fn thread_heading(&self, width: u16) -> String {
        thread_columns(width, |column| column.label.to_owned())
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn thread_row(&self, row: &Row, width: u16, now: i64) -> ThreadRow {
        let unread = row.tags.iter().any(|tag| tag == "unread");
        let columns = thread_columns(width, |column| match column.field {
            ThreadField::State => {
                let selected = if self.tagged.contains(&row.id) {
                    '+'
                } else {
                    ' '
                };
                let state = if unread { '*' } else { ' ' };
                format!("{selected}{state}")
            }
            ThreadField::Age => relative_age(row.timestamp, now),
            ThreadField::Authors => one_line(&row.authors),
            ThreadField::Count if row.matched != row.total => {
                format!("{}/{}", row.matched, row.total)
            }
            ThreadField::Count => row.total.max(1).to_string(),
            ThreadField::Subject => one_line(&row.subject),
        })
        .collect();
        ThreadRow {
            id: row.id.clone(),
            columns,
            unread,
            badges: self.visible_tag_badges(&row.tags).collect(),
        }
    }

    fn split_message(&self, heading: &str, metadata: Vec<String>) -> Option<SplitPane> {
        if self.reader_closed {
            return None;
        }
        let (placement, percent) = match generated::READING_LAYOUTS[self.reading_layout] {
            ReadingLayout::Adaptive {
                side_at,
                side_percent,
                ..
            } if self.width >= side_at => (SplitPlacement::Right, side_percent),
            ReadingLayout::Adaptive { bottom_percent, .. }
            | ReadingLayout::Bottom(bottom_percent) => (SplitPlacement::Bottom, bottom_percent),
            ReadingLayout::Right(percent) => (SplitPlacement::Right, percent),
            ReadingLayout::Full => return None,
        };
        let split = SplitPane {
            placement,
            percent,
            title: heading.into(),
            metadata,
            lines: Vec::new(),
            scroll: 0,
        };
        if self.pane_sizes.is_some() {
            return Some(split);
        }
        let (width, height) = self.split_size(&split);
        (width != 0 && height != 0).then_some(split)
    }

    fn draft_attachments(&self) -> &[OutgoingAttachment] {
        self.draft.as_ref().map_or(&[], DraftSession::attachments)
    }

    fn select_draft_attachment(&mut self, index: usize) {
        if self.draft_attachment != index {
            self.draft_attachment = index;
            if matches!(self.pending_target(), Some(ReadTarget::OpenAttachment)) {
                self.cancel_read();
            }
        }
    }

    fn frame_shell(&self) -> Frame {
        let mailbox = &self.mailboxes[self.mailbox];
        let (heading, content) = generated::screen(self.mode);
        let title = match content {
            Content::Threads => format!(
                "{} · {} · {}{} threads",
                heading,
                mailbox.title,
                self.rows.len(),
                if self.rows_complete { "" } else { "+" }
            ),
            Content::Draft => self
                .draft
                .as_ref()
                .map(|draft| draft.account)
                .or_else(|| self.active_draft_write.as_ref().map(|write| write.account))
                .map_or_else(
                    || heading.to_owned(),
                    |account| format!("{} · {}", heading, self.config.accounts[account].name),
                ),
            _ => heading.into(),
        };
        let metadata = match content {
            Content::Message if !self.showing_raw() => self.message_metadata(),
            Content::Draft if !self.draft_attachments().is_empty() => {
                vec![format!("Attachments: {}", self.draft_attachments().len())]
            }
            _ => Vec::new(),
        };
        let split = (content == Content::Message && !self.showing_raw())
            .then(|| self.split_message(heading, metadata.clone()))
            .flatten();
        let mut frame = Frame {
            title: if split.is_some() {
                format!(
                    "{} · {}",
                    generated::screen(generated::INITIAL_MODE).0,
                    mailbox.title
                )
            } else {
                title
            },
            metadata: if split.is_some() {
                Vec::new()
            } else {
                metadata
            },
            split,
            column_header: (content == Content::Threads).then(String::new),
            sidebar: if self.sidebar {
                self.mailboxes
                    .iter()
                    .enumerate()
                    .map(|(index, view)| {
                        let marker = if index == self.mailbox { "›" } else { " " };
                        format!("{marker} {}", view.title)
                    })
                    .collect()
            } else {
                Vec::new()
            },
            sidebar_selected: self.sidebar.then_some(self.mailbox),
            prompt: self.prompt.as_ref().map(|(prompt, text)| {
                let (label, _) = generated::prompt(*prompt);
                format!("{label}: {text}")
            }),
            revision: self.revision,
            ..Frame::default()
        };
        if self.has_thread_list(&frame) {
            frame.column_header = Some(String::new());
            let (width, _) = self.primary_size(&frame);
            frame.column_header = Some(self.thread_heading(width));
        }
        frame
    }

    pub fn frame(&mut self) -> Frame {
        let mut frame = self.frame_shell();
        if frame.split.is_none()
            && let Some(sizes) = &mut self.pane_sizes
        {
            sizes.detail = None;
        }
        let content = generated::screen(self.mode).1;
        let draft = self.draft.as_ref().filter(|_| {
            content == Content::Draft && !matches!(self.pending_target(), Some(ReadTarget::Editor))
        });
        let has_draft = draft.is_some();
        let has_reading_body = matches!(content, Content::Message | Content::Preview);
        if let Some(draft) = draft {
            let (width, height) = self.primary_size(&frame);
            if let Err(error) = self.text_preview.request(draft, width, height, self.scroll) {
                self.status = format!("Could not display draft: {error:#}");
            }
        } else if !has_reading_body {
            self.text_preview.clear();
        }
        if has_reading_body {
            let (width, height) = self.message_size(&frame);
            let visible = self.visible_message(content, width, height);
            if let Some(split) = &mut frame.split {
                split.lines = visible;
            } else {
                frame.lines = visible;
            }
        }

        if self.has_thread_list(&frame) {
            let (width, height) = self.primary_size(&frame);
            let start = self.thread_start(height);
            let now = chrono::Utc::now().timestamp();
            let rows = self
                .rows
                .iter()
                .skip(start)
                .take(usize::from(height))
                .map(|row| self.thread_row(row, width, now))
                .collect::<Vec<_>>();
            frame.selected = self
                .displayed_thread()
                .checked_sub(start)
                .filter(|&index| index < rows.len());
            frame.thread_rows = Some(ThreadRows {
                mode: self.mode,
                mailbox_revision: self.mailbox_revision,
                rows,
            });
        } else if has_draft {
            if let Some(viewport) = self.text_preview.viewport() {
                frame.lines.clone_from(&viewport.lines);
            }
        } else if !has_reading_body {
            let (lines, selected) = match content {
                Content::Destinations | Content::Mailboxes => (
                    self.chooser_mailboxes(content == Content::Destinations)
                        .map(|(_, view)| view.title.clone())
                        .collect(),
                    Some(self.chooser),
                ),
                Content::Links => (self.links.clone(), Some(self.link)),
                Content::Attachments => (
                    self.attachments
                        .iter()
                        .map(|part| format!("{} · {}", part.name, part.kind))
                        .collect(),
                    Some(self.attachment),
                ),
                Content::DraftAttachments if self.draft_attachments().is_empty() => {
                    (vec!["No attachments".into()], None)
                }
                Content::DraftAttachments => (
                    self.draft_attachments()
                        .iter()
                        .enumerate()
                        .map(|(index, file)| {
                            format!(
                                "Attachment {}: {} · {} · {} B",
                                index + 1,
                                one_line(&file.name),
                                file.content_type,
                                file.bytes.len()
                            )
                        })
                        .collect(),
                    Some(self.draft_attachment),
                ),
                _ => (self.text_lines(self.primary_size(&frame).0), None),
            };
            frame.lines = lines;
            frame.selected = selected;
            if let ScrollPosition::Start(offset) = self.scroll {
                frame.scroll = offset;
            }
        }
        let help = generated::help(self.mode)
            .iter()
            .filter(|(key, _)| key.len() <= 2)
            .take(7)
            .map(|(key, label)| format!("{key} {label}"))
            .collect::<Vec<_>>()
            .join("  ");
        let status = if !self.prefix.is_empty() {
            format!("Key sequence: {:?}", self.prefix)
        } else if let Some(notice) = &self.write_notice {
            notice.clone()
        } else if self.pending_read.is_some() {
            if self.status.is_empty() {
                match self.pending_target() {
                    Some(ReadTarget::List(kind)) => kind.loading(),
                    Some(ReadTarget::Preview(_)) => "Loading calendar invitation… · Esc cancels",
                    Some(ReadTarget::OpenAttachment) => "Opening attachment… · Esc cancels",
                    Some(ReadTarget::Draft) => "Preparing draft… · Esc cancels",
                    Some(ReadTarget::Editor) => "Preparing editor… · Esc cancels",
                    Some(ReadTarget::RawPager) => "Loading raw message… · Esc cancels",
                    Some(ReadTarget::MessageCommand(command)) => command.loading(),
                    Some(ReadTarget::FilingSources) => "Preparing messages to move… · Esc cancels",
                    Some(ReadTarget::Folders) => "Searching for mailboxes… · Esc cancels",
                    _ => "Loading message… · Esc cancels",
                }
                .into()
            } else {
                self.status.clone()
            }
        } else if self.pending_attachment.is_some() {
            if self.status.is_empty() {
                "Loading outgoing attachment… · Esc cancels".into()
            } else {
                self.status.clone()
            }
        } else if let Some(request) = &self.pending {
            if matches!(request.output, MailboxOutput::Showing) {
                "Loading more threads… · Esc cancels".into()
            } else {
                format!("Loading {}… · Esc cancels", request.view.title)
            }
        } else if !self.status.is_empty() {
            self.status.clone()
        } else if has_reading_body && self.text_preview.is_loading() {
            "Wrapping body…".into()
        } else if let Some(write) = &self.active_draft_write {
            write.label().into()
        } else if let Some(filing) = &self.active_filing {
            if filing.reindexing {
                "Indexing moved messages…"
            } else {
                "Moving messages…"
            }
            .into()
        } else if let Some(maintenance) = &self.active_maintenance {
            maintenance.task.label(maintenance.reindexing).into()
        } else if let Some(saving) = self.active_export {
            saving.into()
        } else if self.pending_write.is_some() && !self.marking_read.is_empty() {
            "Waiting for Notmuch to finish marking read… · Esc cancels".into()
        } else if self.pending_write.is_some() && self.pending_tags != 0 {
            "Waiting for tag updates… · Esc cancels".into()
        } else if self.pending_tags != 0 {
            "Updating tags…".into()
        } else if !self.marking_read.is_empty() {
            "Marking read…".into()
        } else if self.read_only {
            "Read only".into()
        } else {
            String::new()
        };
        frame.help = help;
        frame.status = status;
        frame
    }
}

fn changes_mail(action: Action) -> bool {
    matches!(
        action,
        Action::ToggleTag(..)
            | Action::StageMove { .. }
            | Action::ClearReviewTag
            | Action::ToggleUnread
            | Action::Reindex
            | Action::ApplyMoves { .. }
            | Action::ChooseDestination
            | Action::FileMessages { .. }
            | Action::Sync { .. }
            | Action::Postpone { .. }
            | Action::Send { .. }
    )
}

fn waits_for_read_mark(action: Action) -> bool {
    (!matches!(action, Action::Send { .. } | Action::Postpone { .. }) && changes_mail(action))
        || matches!(
            action,
            Action::Attachments
                | Action::OpenAttachment
                | Action::PreviewAttachment { .. }
                | Action::ShowLinks
                | Action::RawPager
                | Action::OpenBrowser
                | Action::OpenMessage
                | Action::PrepareDraft {
                    source: DraftSource::Stored(_)
                        | DraftSource::Reply { .. }
                        | DraftSource::Forward { .. },
                    ..
                }
        )
}

fn waits_for_tag_updates(action: Action) -> bool {
    waits_for_read_mark(action)
        && !matches!(
            action,
            Action::ToggleTag(..)
                | Action::StageMove { .. }
                | Action::ClearReviewTag
                | Action::ToggleUnread
                | Action::ApplyMoves { .. }
                | Action::Sync { .. }
                | Action::Reindex
                | Action::FileMessages { .. }
        )
}

fn physical_inbox<'a>(view: &'a Mailbox, config: &Config) -> Option<&'a str> {
    let path = view.physical.as_deref()?;
    let account = &config.accounts[view.account?];
    (path == account.inbox).then_some(path)
}

fn run_tag_job(
    backend: &Backend,
    config: &Config,
    job: TagJob,
    changes: &mut BTreeMap<String, TagDelta>,
) -> Result<()> {
    let ids = match job.targets {
        TagTargets::Selected(selection) => selection.resolve(backend)?,
        TagTargets::LastInThread { query, thread } => {
            let message = backend
                .thread_headers(&format!("({query}) AND {thread}"), false)?
                .pop()
                .context("no messages match this view")?;
            if job.view.physical.is_some() && message.files.len() <= 1 {
                config.mail_root.as_ref().context("configure mail_root")?;
            }
            if job.view.physical.is_some() || message.files.len() > 1 {
                message_file(backend, config, &job.view, &message.id)?;
            }
            BTreeSet::from([message.id])
        }
    };
    let inbox = physical_inbox(&job.view, config);
    match job.operation {
        TagOperation::Stage(toggle) => mail_moves::stage(
            backend,
            config,
            &ids,
            inbox,
            toggle,
            generated::MOVE_ROUTES,
            changes,
        ),
        TagOperation::Toggle(toggle) => {
            mail_moves::toggle_tags(backend, &ids, inbox, toggle, changes)
        }
        TagOperation::ClearReviewTag(tag) => {
            for id in ids {
                TagDelta::remove(tag).write(backend, &id, changes)?;
            }
            Ok(())
        }
        TagOperation::Unread => mail_moves::toggle_tags(
            backend,
            &ids,
            inbox,
            TagToggle {
                tag: "unread",
                remove: &[],
            },
            changes,
        ),
    }
}

fn run_maintenance(
    task: Maintenance,
    backend: &Backend,
    config: &Config,
    finished: &Sender<WriteResult>,
) -> Result<()> {
    let notmuch = config.notmuch_config.as_deref();
    match task {
        Maintenance::Reindex => backend.reindex().context("Could not reindex mail"),
        Maintenance::Sync => {
            operations::run_mail_hook(&config.sync_command, notmuch).context("Mail sync failed")?;
            let _ = finished.try_send(WriteResult::MaintenanceReindexing);
            backend
                .reindex()
                .context("Mail synchronized but reindexing failed")
        }
        Maintenance::ApplyMoves(routes) => {
            mail_moves::apply(backend, config, routes).context("Could not apply staged moves")?;
            let hook = match config.move_command.as_slice() {
                [] if config.mail_root.is_some() => return Ok(()),
                [] => Ok(()),
                command => operations::run_mail_hook(command, notmuch)
                    .context("Automatic move rules failed"),
            };
            let _ = finished.try_send(WriteResult::MaintenanceReindexing);
            let indexed = backend.reindex().context("Could not index moved mail");
            match (hook, indexed) {
                (Err(hook), Err(indexed)) => Err(hook.context(format!("{indexed:#}"))),
                (Err(error), _) | (_, Err(error)) => Err(error),
                (Ok(()), Ok(())) => Ok(()),
            }
        }
    }
}

fn send_mail(draft: &mut DraftSession, config: &Config, sent_copy: Folder) -> Result<()> {
    if draft.finish_accepted()? {
        return Ok(());
    }
    let account = &config.accounts[draft.account];
    let copy = if account.copy_sent {
        let root = config
            .mail_root
            .as_ref()
            .context("configure mail_root for Sent copies")?;
        let folder = account
            .folder(sent_copy)
            .context("configure a Sent folder")?;
        Some(folders::filing_destination(root, folder, false)?)
    } else {
        None
    };
    draft.submit(account, copy.as_deref())
}

fn write_draft(
    task: DraftWrite,
    draft: &mut DraftSession,
    config: &Config,
) -> Result<Option<anyhow::Error>> {
    let folder = match task {
        DraftWrite::Send(sent_copy) => {
            send_mail(draft, config, sent_copy)?;
            return Ok(None);
        }
        DraftWrite::Postpone(folder) => folder,
    };
    let save = || -> Result<PathBuf> {
        let account = &config.accounts[draft.account];
        let root = config.mail_root.as_ref().context("configure mail_root")?;
        let name = account
            .folder(folder)
            .context("configure a Drafts folder")?;
        draft.postpone(&folders::filing_destination(root, name, false)?)
    };
    match save() {
        Ok(_) => Ok(None),
        Err(error) if error.is::<operations::PublishedMaildirError>() => Ok(Some(error)),
        Err(error) => Err(error).context("Could not save draft. Draft retained"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    const DRAFT_TEXT: &str = "To: \nSubject: Pending draft\n\nDraft body\n";

    #[test]
    fn staged_attachment_uses_a_private_file_and_directory() -> Result<()> {
        let bytes = [0, 1, 2, 255];
        let result = stage_attachment("../notes.bin", &bytes, &Cancellation::new())?;
        let ReaderResult::OpenAttachment { directory, path } = result else {
            anyhow::bail!("expected a staged attachment");
        };
        assert_eq!(path, directory.path().join("notes.bin"));
        assert_eq!(fs::read(&path)?, bytes);
        #[cfg(windows)]
        assert_eq!(safe_basename("C:notes.bin"), "attachment");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(directory.path())?.permissions().mode() & 0o077,
                0
            );
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        }
        Ok(())
    }

    fn completed<T>(results: Receiver<LoadResult<T>>, timeout: Duration) -> Result<LoadResult<T>> {
        smol::block_on(smol::future::race(
            async { results.recv().await.context("receive worker result") },
            async {
                smol::Timer::after(timeout).await;
                anyhow::bail!("worker timed out")
            },
        ))
    }

    fn app_fixture(root: &std::path::Path) -> Result<App> {
        let mut config: Config = toml::from_str(
            r#"
            [[accounts]]
            name = "Fixture"
            address = "fixture@example.invalid"
            inbox = "Inbox"
            drafts = "Drafts"
        "#,
        )?;
        config.mail_root = Some(root.to_owned());
        config.notmuch_config = Some(root.join("unused-notmuch-config"));
        let mut app = App::new(config, false, None)?;
        app.loader.cancel();
        app.pending = None;
        Ok(app)
    }

    fn compose_fixture(root: &std::path::Path) -> Result<App> {
        let mut app = app_fixture(root)?;
        app.draft = Some(DraftSession::new(0, DRAFT_TEXT.into()));
        app.enter(Mode::Compose)?;
        Ok(app)
    }

    #[test]
    fn pending_moves_is_an_inspection_view_without_a_physical_destination() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = app_fixture(root.path())?;
        app.mailbox = app
            .mailboxes
            .iter()
            .position(|view| view.id == "pending-moves")
            .unwrap();
        assert!(matches!(
            app.mailboxes[app.mailbox].review,
            Some(Review::PendingMoves)
        ));
        assert!(
            !app.chooser_mailboxes(true)
                .any(|(index, _)| index == app.mailbox)
        );
        app.mode = Mode::Pager;
        app.mark_current_read()?;
        app.target_tagged = true;
        let error = app
            .act(Action::StageMove {
                tag: "to-trash",
                remove: &[],
            })
            .unwrap_err();
        assert!(error.to_string().contains("inspection"));
        assert!(app.target_tagged);
        assert!(app.act(Action::ChooseDestination).is_err());
        let spam = app
            .mailboxes
            .iter()
            .find(|view| view.id == "spam-review")
            .unwrap();
        assert_eq!(spam.query, "tag:\"spam-review\"");
        assert!(spam.physical.is_none());
        Ok(())
    }

    #[test]
    fn compose_shows_the_attachment_count_above_the_draft() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = compose_fixture(root.path())?;
        assert!(app.frame_shell().metadata.is_empty());

        let draft = app.draft.as_mut().unwrap();
        draft.restore_attachments(vec![OutgoingAttachment {
            name: "notes.txt".into(),
            content_type: "text/plain".into(),
            bytes: Arc::new(b"Meeting notes".to_vec()),
        }])?;
        assert_eq!(app.frame_shell().metadata, ["Attachments: 1"]);
        app.draft.as_mut().unwrap().remove_attachment(0)?;
        assert!(app.frame_shell().metadata.is_empty());
        Ok(())
    }

    #[test]
    fn leaving_draft_attachments_restores_the_compose_scroll() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = compose_fixture(root.path())?;
        app.scroll = ScrollPosition::Start(20);
        let key = |ch| Input::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char(ch)));
        app.update(key('v'));
        let frame = app.frame();
        assert_eq!(app.mode, Mode::DraftAttachments);
        assert_eq!(frame.lines, ["No attachments"]);
        assert_eq!(frame.selected, None);
        app.update(key('q'));
        assert_eq!(app.mode, Mode::Compose);
        assert_eq!(app.scroll, ScrollPosition::Start(20));
        Ok(())
    }

    #[test]
    fn changing_the_draft_selection_cancels_an_open_request_before_removal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = compose_fixture(root.path())?;
        let files = ["keep.txt", "remove.txt"]
            .into_iter()
            .map(|name| OutgoingAttachment {
                name: name.into(),
                content_type: "text/plain".into(),
                bytes: Arc::new(b"Notes".to_vec()),
            });
        let draft = app.draft.as_mut().unwrap();
        draft.restore_attachments(files.collect())?;
        app.enter(Mode::DraftAttachments)?;
        let (started, observed) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let timeout = Duration::from_secs(3);
        app.reader = Loader::start("gated-draft-attachment-open", move |request, cancel| {
            let ReadRequest::DraftAttachment { name, bytes } = request else {
                anyhow::bail!("expected a draft attachment");
            };
            started.send((bytes.clone(), cancel.clone()))?;
            proceed.recv_timeout(timeout)?;
            stage_attachment(&name, &bytes, &cancel)
        });
        app.act(Action::OpenDraftAttachment)?;
        let (bytes, cancellation) = observed.recv_timeout(timeout)?;
        assert!(Arc::ptr_eq(&bytes, &app.draft_attachments()[0].bytes));
        app.update(Input::Pointer(Pointer {
            revision: app.revision,
            pane: PointerPane::Primary,
            action: PointerAction::Click(1),
        }));
        assert!(cancellation.is_cancelled());
        assert!(app.pending_read.is_none());
        release.send(())?;
        let remove = || Input::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Char('x')));
        app.update(remove());
        assert_eq!(app.draft_attachments()[0].name, "keep.txt");
        assert_eq!(app.frame().selected, Some(0));
        app.update(remove());
        assert_eq!(app.frame().selected, None);
        app.update(remove());
        assert_eq!(app.frame().status, "No attachment selected");
        Ok(())
    }

    #[test]
    fn editor_staging_can_be_cancelled_and_retried_without_losing_the_draft() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = compose_fixture(root.path())?;
        let (started, observed) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let timeout = Duration::from_secs(3);
        app.reader = Loader::start("gated-editor-staging", move |request, cancel| {
            let ReadRequest::Editor(preparation) = request else {
                anyhow::bail!("expected editor staging");
            };
            started.send(cancel.clone())?;
            ensure!(proceed.recv_timeout(timeout)?, "failed to stage draft");
            preparation.stage(&cancel).map(ReaderResult::Editor)
        });
        let key = |code| Input::Key(KeyEvent::new(KeyEventKind::Press, code));
        app.scroll = ScrollPosition::Start(3);
        assert_eq!(app.update(key(KeyCode::Char('e'))), AppUpdate::Redraw);
        let cancelled = observed.recv_timeout(timeout)?;
        let ticket = app.pending_read.as_ref().unwrap().ticket;
        assert_eq!(app.update(Input::Resize(120, 30)), AppUpdate::Redraw);
        assert_eq!(app.frame().status, "Preparing editor… · Esc cancels");
        app.act(Action::Move(1))?;
        assert_eq!(app.scroll, ScrollPosition::Start(3));
        assert_eq!(app.update(key(KeyCode::Esc)), AppUpdate::Redraw);
        assert!(cancelled.is_cancelled());
        assert_eq!(app.frame().status, "Editor preparation cancelled");

        let draft = app.draft.as_ref().unwrap();
        let stale = draft
            .editor_preparation("unused".into())?
            .stage(&Cancellation::new())?;
        assert_eq!(
            app.reader_loaded(LoadResult {
                ticket,
                complete: true,
                result: Ok(ReaderResult::Editor(stale)),
            }),
            AppUpdate::Keep
        );
        release.send(true)?;

        for (ready, outcome) in [(false, AppUpdate::Redraw), (true, AppUpdate::Suspend)] {
            assert_eq!(app.update(key(KeyCode::Char('e'))), AppUpdate::Redraw);
            observed.recv_timeout(timeout)?;
            release.send(ready)?;
            assert_eq!(
                app.reader_loaded(completed(app.reader_results(), timeout)?),
                outcome
            );
            assert_eq!(app.mode, Mode::Compose);
            assert_eq!(app.draft.as_ref().unwrap().text.as_str(), DRAFT_TEXT);
            assert_eq!(app.has_external(), ready);
            if !ready {
                assert_eq!(app.frame().status, "failed to stage draft");
            }
        }
        Ok(())
    }

    fn thread_row(id: &str) -> Row {
        Row {
            id: id.into(),
            subject: format!("Fixture {id}"),
            authors: "Fixture sender".into(),
            tags: Vec::new(),
            timestamp: 0,
            total: 1,
            matched: 1,
        }
    }

    fn thread_click(frame: Frame, row: usize) -> Input {
        let threads = frame.thread_rows.expect("frame has thread rows");
        Input::Pointer(Pointer {
            revision: frame.revision,
            pane: PointerPane::Primary,
            action: PointerAction::ThreadClick {
                row,
                id: threads.rows[row].id.clone(),
                mode: threads.mode,
                mailbox_revision: threads.mailbox_revision,
            },
        })
    }

    #[test]
    fn split_uses_workspace_breakpoint_and_each_panes_viewport() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = app_fixture(root.path())?;
        app.enable_workspace();
        app.mode = Mode::Pager;
        app.sidebar = true;
        for (columns, threads, reader, direction, expected) in [
            (
                159,
                (159, 14),
                (159, 15),
                SplitPlacement::Bottom,
                ((128, 10), (128, 12)),
            ),
            (
                160,
                (83, 30),
                (76, 30),
                SplitPlacement::Right,
                ((52, 26), (76, 27)),
            ),
        ] {
            app.update(Input::Resize(columns, 30));
            app.update(Input::PaneResize(
                PointerPane::Primary,
                threads.0,
                threads.1,
            ));
            let size = || Input::PaneResize(PointerPane::Detail, reader.0, reader.1);
            assert_eq!(app.update(size()), AppUpdate::Redraw);
            assert_eq!(app.update(size()), AppUpdate::Keep);
            let frame = app.frame();
            assert_eq!(frame.split.as_ref().unwrap().placement, direction);
            assert_eq!(
                (app.primary_size(&frame), app.message_size(&frame)),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn paste_appends_printable_text_only_to_a_prompt() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = app_fixture(root.path())?;
        assert_eq!(app.update(Input::Paste("q".into())), AppUpdate::Keep);
        app.act(Action::Prompt(PromptId::Limit))?;
        assert_eq!(
            app.update(Input::Paste("from:café\x1b\n".into())),
            AppUpdate::Redraw
        );
        assert_eq!(
            app.prompt.as_ref().map(|(_, text)| text.as_str()),
            Some("from:café")
        );
        Ok(())
    }

    #[test]
    fn reader_can_reopen_after_native_close_in_one_input_burst() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = app_fixture(root.path())?;
        app.enable_workspace();
        app.enter(Mode::Pager)?;
        app.update(Input::ReaderClosed);
        assert!(app.frame_shell().split.is_none());

        app.back()?;
        app.enter(Mode::Pager)?;
        assert!(app.frame_shell().split.is_some());

        app.update(Input::ReaderClosed);
        app.act(Action::CycleReadingLayout)?;
        assert!(app.frame_shell().split.is_some());
        Ok(())
    }

    #[test]
    fn opens_the_clicked_thread_after_a_repaint_and_appended_results() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = app_fixture(root.path())?;
        app.rows = vec![thread_row("thread:first"), thread_row("thread:second")];
        let frame = app.frame();
        let displayed_revision = frame.revision;
        app.rows.push(thread_row("thread:third"));
        app.status = "Background result".into();
        app.terminal_update();
        assert_ne!(app.revision, displayed_revision);

        app.update(thread_click(frame, 1));
        assert!(
            matches!(app.pending_target(), Some(ReadTarget::Thread(thread)) if thread.id == "thread:second")
        );
        Ok(())
    }

    #[test]
    fn drops_clicks_when_the_thread_row_or_mailbox_scope_changes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = app_fixture(root.path())?;
        app.rows = vec![thread_row("thread:first"), thread_row("thread:second")];
        let click = thread_click(app.frame(), 1);
        app.rows.swap(0, 1);
        app.update(click);
        assert!(app.pending_read.is_none());

        let click = thread_click(app.frame(), 1);
        app.request_mailbox(app.mailbox, "from:fixture@example.invalid".into(), false)?;
        let ticket = app.pending.as_ref().unwrap().ticket;
        app.mailbox_loaded(LoadResult {
            ticket,
            result: Ok(vec![
                thread_row("thread:second"),
                thread_row("thread:first"),
            ]),
            complete: true,
        });
        app.update(click);
        assert!(app.pending_read.is_none());
        assert_eq!(app.mode, Mode::Index);
        Ok(())
    }

    #[test]
    fn postponing_hands_the_draft_to_the_writer_before_touching_maildir() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = compose_fixture(root.path())?;
        let (writes, jobs) = channel::unbounded();
        app.writes = writes;

        app.act(Action::Postpone {
            folder: Folder::Drafts,
            success: "Draft saved",
        })?;
        let MailWrite::WriteDraft { mut draft, task } = jobs.try_recv()? else {
            anyhow::bail!("expected a queued draft write");
        };
        assert_eq!(draft.text.as_str(), DRAFT_TEXT);
        assert!(!root.path().join("Drafts").exists());
        assert_eq!(app.update(Input::Resize(120, 30)), AppUpdate::Redraw);
        assert_eq!(app.frame().status, "Saving draft…");
        app.act(Action::Back)?;
        assert_eq!(app.mode, Mode::Index);
        assert!(app.act(Action::Quit).is_err());

        assert!(write_draft(task, &mut draft, &app.config)?.is_none());
        app.write_finished(WriteResult::DraftWriteReindexing);
        app.write_finished(WriteResult::DraftWritten {
            indexed: Ok(()),
            warning: None,
        });
        assert_eq!(app.mode, Mode::Index);
        assert_eq!(app.frame().status, "Draft saved");
        assert_eq!(fs::read_dir(root.path().join("Drafts/cur"))?.count(), 1);
        Ok(())
    }

    #[test]
    fn compose_waits_for_the_selected_attachment_and_rejects_cancelled_results() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = compose_fixture(root.path())?;
        let path = root.path().join("report.pdf");
        fs::write(&path, b"example report")?;
        let (started, observed) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let timeout = Duration::from_secs(3);
        app.outgoing_files =
            Loader::start("gated-attachment-read", move |path: PathBuf, cancel| {
                started.send(cancel.clone())?;
                proceed.recv_timeout(timeout)?;
                read_outgoing_attachment(&path, &cancel)
            });
        let input = path.to_string_lossy().into_owned();
        app.apply_text(TextInput::AttachFile, input.clone())?;
        let cancelled_ticket = app.pending_attachment.unwrap();
        let first_read = observed.recv_timeout(timeout)?;
        assert_eq!(app.update(Input::Resize(120, 30)), AppUpdate::Redraw);
        assert_eq!(
            app.frame().status,
            "Loading outgoing attachment… · Esc cancels"
        );
        assert!(app.act(Action::Prompt(PromptId::ConfirmSend)).is_err());
        assert!(app.act(Action::Prompt(PromptId::ConfirmDiscard)).is_err());
        assert!(
            app.act(Action::Postpone {
                folder: Folder::Drafts,
                success: "Draft saved"
            })
            .is_err()
        );
        assert!(
            app.draft
                .as_ref()
                .unwrap()
                .attachment_names()
                .next()
                .is_none()
        );

        app.update(Input::Key(KeyEvent::new(KeyEventKind::Press, KeyCode::Esc)));
        assert!(first_read.is_cancelled());
        assert_eq!(app.mode, Mode::Compose);
        assert_eq!(app.frame().status, "Outgoing attachment load cancelled");
        app.reader = Loader::start("available-mail-reader", |_, _| {
            Ok(ReaderResult::Folders(vec![]))
        });
        let mail_ticket = app.reader.request(ReadRequest::DiscoverFolders)?;
        let mail = completed(app.reader_results(), timeout)?;
        assert_eq!(mail.ticket, mail_ticket);
        assert!(matches!(mail.result?, ReaderResult::Folders(_)));
        app.apply_text(TextInput::AttachFile, input)?;
        let stale = read_outgoing_attachment(&path, &Cancellation::new())?;
        assert!(matches!(
            app.outgoing_attachment_loaded(LoadResult {
                ticket: cancelled_ticket,
                complete: true,
                result: Ok(stale),
            }),
            AppUpdate::Keep
        ));

        release.send(())?;
        let retry = observed.recv_timeout(timeout)?;
        assert!(!retry.is_cancelled());
        release.send(())?;
        let result = completed(app.outgoing_attachment_results(), timeout)?;
        app.outgoing_attachment_loaded(result);
        let draft = app.draft.as_ref().unwrap();
        assert_eq!(draft.text.as_str(), DRAFT_TEXT);
        assert_eq!(draft.attachment_names().collect::<Vec<_>>(), ["report.pdf"]);
        Ok(())
    }
}

fn prepare_viewport(
    mut wrapped: terminal::WrappedText,
    text: &str,
    height: u16,
    cancel: &Cancellation,
) -> Result<FirstBodyPage> {
    wrapped.through_while(text, usize::from(height), || !cancel.is_cancelled());
    ensure!(!cancel.is_cancelled(), "cancelled");
    Ok(FirstBodyPage {
        width: wrapped.width(),
        prepared_rows: height,
        lines: wrapped.into_rows(),
    })
}

fn select_sender(
    config: &Config,
    view: &Mailbox,
    rules: &[SenderRule],
    files: Option<&[PathBuf]>,
) -> Result<usize> {
    rules
        .iter()
        .find_map(|rule| match rule {
            SenderRule::SelectedMailbox => view.account,
            SenderRule::UniqueMessageFolder => unique_owner(config, files?),
            SenderRule::OnlyAccount => (config.accounts.len() == 1).then_some(0),
            SenderRule::FirstAccount => (!config.accounts.is_empty()).then_some(0),
        })
        .context("select a physical account mailbox to choose a sender")
}

fn prepare_message_draft(
    backend: &Backend,
    config: &Config,
    cancel: &Cancellation,
    request: DraftRequest,
) -> Result<DraftSession> {
    let DraftRequest {
        view,
        message,
        source,
        senders,
    } = request;
    let message = match message {
        DraftMessage::Open(message) => *message,
        DraftMessage::Thread(thread) => {
            let message = read_thread_headers(backend, thread)?
                .pop()
                .context("no messages match this view")?;
            if matches!(source, DraftSource::Forward { .. }) {
                read_body(backend, config, &view, &message.id, &message.files)?
            } else {
                message
            }
        }
    };
    ensure!(!cancel.is_cancelled(), "cancelled");
    let account = select_sender(config, &view, senders, Some(&message.files))?;
    let sender = || config.accounts[account].sender();
    match source {
        DraftSource::Stored(role) => {
            let (_, path) = message_file(backend, config, &view, &message.id)?
                .context("select a physical Drafts mailbox")?;
            let root = config
                .mail_root
                .as_ref()
                .context("configure mail_root for Drafts")?;
            let folder = config.accounts[account]
                .folder(role)
                .context("configure a Drafts folder")?;
            let expected = fs::canonicalize(root.join(folder)).context("resolve Drafts folder")?;
            ensure!(
                mail_moves::physical_folder(&path).as_deref() == Some(expected.as_path()),
                "selected message has no file in that Drafts folder"
            );
            let source = operations::MaildirSource::open(&path)?;
            let bytes = source.read_bytes()?;
            ensure!(!cancel.is_cancelled(), "cancelled");
            let imported = crate::draft::import_stored(bytes)?;
            ensure!(!cancel.is_cancelled(), "cancelled");
            source.ensure_current()?;
            let mut draft = DraftSession::new(account, imported.text).with_source(source);
            draft.restore_attachments(imported.attachments)?;
            Ok(draft)
        }
        DraftSource::Reply { all } => {
            let duplicate =
                message_file(backend, config, &view, &message.id)?.map(|(index, _)| index);
            let reply = backend.reply_duplicate(&message.id, all, duplicate)?;
            Ok(DraftSession::new(
                account,
                set_from(&String::from_utf8(reply)?, &sender()?.to_string()),
            ))
        }
        DraftSource::Forward { introduction } => {
            let text = format!(
                "From: {}\nTo: \nSubject: Fwd: {}\n\n{introduction}\nFrom: {}\n\n{}",
                sender()?,
                one_line(&message.subject),
                one_line(&message.from),
                message.body
            );
            Ok(DraftSession::new(account, text))
        }
        DraftSource::New => anyhow::bail!("new draft does not have a source message"),
    }
}

fn read_thread_headers(backend: &Backend, request: ThreadRequest) -> Result<Vec<Message>> {
    let messages = backend.thread_headers(
        &format!("({}) AND {}", request.query, request.thread),
        request.include_excluded,
    )?;
    ensure!(!messages.is_empty(), "no messages match this view");
    Ok(messages)
}

fn prepare_filing_sources(
    backend: &Backend,
    config: &Config,
    view: &Mailbox,
    selection: MailSelection,
) -> Result<Vec<operations::MaildirSource>> {
    selection
        .resolve(backend)?
        .into_iter()
        .map(|id| {
            let (_, path) = message_file(backend, config, view, &id)?
                .context("select a physical copy before moving this message")?;
            operations::MaildirSource::open(&path)
        })
        .collect()
}

fn run_filing(
    backend: &Backend,
    config: &Config,
    folder: &str,
    discovered: bool,
    sources: &mut Vec<operations::MaildirSource>,
    finished: &Sender<WriteResult>,
) -> Result<()> {
    let root = config.mail_root.as_ref().context("configure mail_root")?;
    let destination = folders::filing_destination(root, folder, discovered)?;
    for source in &*sources {
        source
            .ensure_current()
            .context("selected Maildir file changed before filing")?;
    }

    let count = sources.len();
    let moved = (|| -> Result<()> {
        while let Some(source) = sources.last() {
            let transfer = source.move_to(&destination);
            if transfer.is_ok()
                || transfer
                    .as_ref()
                    .is_err_and(|error| error.is::<operations::CommittedMoveError>())
            {
                sources.pop();
            }
            transfer?;
        }
        Ok(())
    })();
    let completed = count - sources.len();
    let _ = finished.try_send(WriteResult::FilingReindexing);
    let indexed = backend.reindex();
    match (moved, indexed) {
        (Ok(()), indexed) => {
            indexed.with_context(|| format!("Moved to {folder}, but reindexing failed"))
        }
        (Err(error), indexed) => {
            let error = error.context(format!("Filing stopped after {completed} of {count} moves"));
            match indexed {
                Ok(()) => Err(error),
                Err(index_error) => {
                    Err(error.context(format!("Reindexing also failed: {index_error:#}")))
                }
            }
        }
    }
}

fn read_body(
    backend: &Backend,
    config: &Config,
    view: &Mailbox,
    id: &str,
    files: &[PathBuf],
) -> Result<Message> {
    if let Some(copy) = read_copy(backend, config, view, id, files)? {
        return Ok(copy);
    }
    let loaded = backend.message(id, None)?;
    if view.physical.is_some()
        && loaded.files.first() != files.first()
        && let Some(copy) = read_copy(backend, config, view, id, &loaded.files)?
    {
        return Ok(copy);
    }
    Ok(loaded)
}

fn read_copy(
    backend: &Backend,
    config: &Config,
    view: &Mailbox,
    id: &str,
    files: &[PathBuf],
) -> Result<Option<Message>> {
    if files.len() > 1 {
        return match message_file(backend, config, view, id)? {
            Some((index, path)) => {
                let copy = backend.message(id, Some(index))?;
                ensure!(
                    copy.files.get(index) == Some(&path),
                    "selected message copy changed while loading"
                );
                Ok(Some(copy))
            }
            None => backend.message(id, None).map(Some),
        };
    }
    if let Some(physical) = &view.physical {
        let root = config.mail_root.as_ref().context("configure mail_root")?;
        let expected = fs::canonicalize(root.join(physical)).context("resolve selected mailbox")?;
        ensure!(
            files
                .iter()
                .any(|file| mail_moves::physical_folder(file).as_ref() == Some(&expected)),
            "message no longer has a file in the selected physical mailbox"
        );
    }
    Ok(None)
}

fn unique_owner(config: &Config, files: &[PathBuf]) -> Option<usize> {
    let root = config.mail_root.as_ref()?;
    let mut matches = config
        .accounts
        .iter()
        .enumerate()
        .filter(|(_, account)| files.iter().any(|file| account_owns(root, account, file)));
    let first = matches.next()?.0;
    matches.next().is_none().then_some(first)
}

fn message_file(
    backend: &Backend,
    config: &Config,
    mailbox: &Mailbox,
    id: &str,
) -> Result<Option<(usize, PathBuf)>> {
    let Some(root) = &config.mail_root else {
        return Ok(None);
    };
    let files = backend.message_files(id)?;
    let account = mailbox
        .account
        .or_else(|| unique_owner(config, &files))
        .or_else(|| (config.accounts.len() == 1).then_some(0));
    let exact = mailbox.physical.as_deref().or_else(|| {
        mailbox
            .folder
            .and_then(|folder| account.and_then(|index| config.accounts[index].folder(folder)))
    });
    if let Some(expected) = exact.and_then(|folder| fs::canonicalize(root.join(folder)).ok()) {
        if let Some(found) = files.iter().enumerate().find(|(_, file)| {
            mail_moves::physical_folder(file).is_some_and(|folder| folder == expected)
        }) {
            return Ok(Some((found.0, found.1.clone())));
        }
    }
    ensure!(
        mailbox.physical.is_none(),
        "message no longer has a file in the selected physical mailbox"
    );
    let Some(index) = account else {
        ensure!(
            files.len() <= 1,
            "choose a physical mailbox for this message"
        );
        return Ok(files.into_iter().enumerate().next());
    };
    let account = &config.accounts[index];
    Ok(files
        .into_iter()
        .enumerate()
        .find(|(_, file)| account_owns(root, account, file)))
}

fn thread_columns(
    width: u16,
    mut render: impl FnMut(&carta_codegen::ThreadColumn) -> String,
) -> impl Iterator<Item = (ThreadField, String)> {
    generated::THREAD_COLUMNS
        .iter()
        .filter(move |column| width >= column.visible_at)
        .map(move |column| {
            let value = render(column);
            let text = match column.width {
                Some(width) => terminal::fit_cell(&value, width),
                None => value,
            };
            (column.field, text)
        })
}

fn relative_age(timestamp: i64, now: i64) -> String {
    if timestamp <= 0 {
        return "—".into();
    }
    let age = now.saturating_sub(timestamp);
    for (seconds, suffix) in [(31_536_000, "y"), (86_400, "d"), (3_600, "h"), (60, "m")] {
        if age >= seconds {
            return format!("{}{suffix}", age / seconds);
        }
    }
    "now".into()
}

fn mailbox_query(view: &Mailbox, limit: &str) -> String {
    if limit.is_empty() {
        view.query.clone()
    } else {
        format!("({}) AND ({limit})", view.query)
    }
}

fn account_owns(
    root: &std::path::Path,
    account: &crate::config::Account,
    file: &std::path::Path,
) -> bool {
    let Some(folder) = mail_moves::physical_folder(file) else {
        return false;
    };
    [
        Folder::Inbox,
        Folder::Archive,
        Folder::Trash,
        Folder::Drafts,
        Folder::Sent,
        Folder::Starred,
    ]
    .into_iter()
    .filter_map(|role| account.folder(role))
    .any(|name| fs::canonicalize(root.join(name)).is_ok_and(|path| path == folder))
}

fn set_from(text: &str, sender: &str) -> String {
    let mut output = format!("From: {sender}\n");
    let mut skip = false;
    let mut headers = true;
    for line in text.split_inclusive('\n') {
        if headers && line.trim_end_matches(['\r', '\n']).is_empty() {
            headers = false;
            skip = false;
        } else if headers && !line.starts_with([' ', '\t']) {
            skip = line
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("from:"));
        }
        if !skip {
            output.push_str(line);
        }
    }
    output
}

fn safe_basename(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = name.chars().filter(|ch| !ch.is_control()).collect();
    if clean.trim().is_empty()
        || matches!(clean.as_str(), "." | "..")
        || (cfg!(windows) && clean.contains(':'))
    {
        "attachment".into()
    } else {
        clean
    }
}

fn stage_attachment(name: &str, bytes: &[u8], cancel: &Cancellation) -> Result<ReaderResult> {
    ensure!(!cancel.is_cancelled(), "cancelled");
    let directory = operations::private_temp_dir("carta-attachment-")
        .context("create private attachment directory")?;
    let path = directory.path().join(safe_basename(name));
    save_private(&path, bytes).context("write private attachment file")?;
    ensure!(!cancel.is_cancelled(), "cancelled");
    Ok(ReaderResult::OpenAttachment { directory, path })
}

fn save_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent).context("create private output file")?;
    std::io::Write::write_all(file.as_file_mut(), bytes)?;
    file.persist_noclobber(path).map_err(|error| error.error)?;
    Ok(())
}

fn combined_folder_query(config: &Config, folder: Folder, filter: &str) -> Option<String> {
    let folders = config
        .accounts
        .iter()
        .filter_map(|account| account.folder(folder))
        .map(folder_query)
        .collect::<Vec<_>>();
    if folders.is_empty() && !(config.accounts.is_empty() && folder == Folder::Inbox) {
        return None;
    }
    let mut query = if folders.is_empty() {
        "*".into()
    } else {
        format!("({})", folders.join(" OR "))
    };
    if !filter.is_empty() {
        query = format!("{query} AND ({filter})");
    }
    Some(query)
}

fn mailboxes(config: &Config) -> Vec<Mailbox> {
    let mut mailboxes = Vec::new();
    for view in generated::VIEWS {
        let (query, folder, review) = match view.source {
            ViewSource::Folder { folder, filter } => {
                let Some(query) = combined_folder_query(config, folder, filter) else {
                    continue;
                };
                (query, Some(folder), None)
            }
            ViewSource::PendingMoves => {
                let Some(query) = mail_moves::pending_query(
                    config.accounts.iter().map(|account| account.inbox.as_str()),
                    generated::MOVE_ROUTES,
                ) else {
                    continue;
                };
                (query, Some(Folder::Inbox), Some(Review::PendingMoves))
            }
            ViewSource::TagReview(tag) => {
                (mail_moves::tag_query(tag), None, Some(Review::Tag(tag)))
            }
        };
        mailboxes.push(Mailbox {
            id: view.id.into(),
            title: view.title.into(),
            query,
            account: None,
            folder,
            physical: None,
            discovered: false,
            review,
        });
    }
    for (index, account) in config.accounts.iter().enumerate() {
        for view in generated::VIEWS {
            let ViewSource::Folder { folder, filter: "" } = view.source else {
                continue;
            };
            if let Some(physical) = account.folder(folder) {
                mailboxes.push(Mailbox {
                    id: format!("{}:{}", account.name, view.id),
                    title: format!("{} · {}", account.name, view.title),
                    query: folder_query(physical),
                    account: Some(index),
                    folder: Some(folder),
                    physical: Some(physical.to_owned()),
                    discovered: false,
                    review: None,
                });
            }
        }
    }
    if let Some(root) = &config.mail_root {
        append_discovered(config, &mut mailboxes, folders::discover(root));
    }
    mailboxes
}

fn append_discovered(config: &Config, mailboxes: &mut Vec<Mailbox>, folders: Vec<String>) {
    let listed: BTreeSet<_> = mailboxes
        .iter()
        .filter_map(|view| view.physical.clone())
        .collect();
    for name in folders.into_iter().filter(|name| !listed.contains(name)) {
        mailboxes.push(Mailbox {
            id: String::new(),
            title: name.clone(),
            query: folder_query(&name),
            account: folders::owner(&name, &config.accounts),
            folder: None,
            physical: Some(name),
            discovered: true,
            review: None,
        });
    }
}

fn key(event: &KeyEvent) -> Option<Key> {
    if event.modifiers == KeyModifiers::CONTROL {
        return match event.code {
            KeyCode::Char(ch) => Some(Key::Ctrl(ch)),
            _ => None,
        };
    }
    if event
        .modifiers
        .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
    {
        return None;
    }
    Some(match event.code {
        KeyCode::Char(ch) => Key::Char(ch),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Escape,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        _ => return None,
    })
}
