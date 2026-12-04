use crate::generated::Lookup;
use crate::{
    backend::{Attachment, Backend, Message, Row},
    compose::{DraftSession, EditorJob, OutgoingAttachment},
    config::{Config, folder_query},
    folders, generated, mail_moves, operations,
    terminal::{self, Frame, Input, Update},
};
use anyhow::{Context, Result, ensure};
use carta_codegen::{
    Action, Condition, Content, DraftSource, Folder, Key, Mode, PromptId, PromptInitial,
    SenderRule, TextInput,
};
use iocraft::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::{
    collections::{BTreeSet, VecDeque},
    fs,
    path::PathBuf,
};

struct Mailbox {
    id: String,
    title: String,
    query: String,
    account: Option<usize>,
    folder: Option<Folder>,
    physical: Option<String>,
    discovered: bool,
}

enum External {
    Edit(EditorJob),
    Browser(Vec<String>, Vec<u8>),
    OpenPath(PathBuf),
    OpenUrl(String),
    Hook {
        label: &'static str,
        command: Vec<String>,
    },
    Send {
        sent_copy: Folder,
    },
}

type Continuation = fn(&mut App) -> Result<()>;

pub struct App {
    config: Config,
    backend: Backend,
    mailboxes: Vec<Mailbox>,
    mailbox: usize,
    mode: Mode,
    previous: Vec<Mode>,
    rows: Vec<Row>,
    selected: usize,
    messages: Vec<Message>,
    attachments: Vec<Attachment>,
    attachment: usize,
    links: Vec<String>,
    link: usize,
    preview_dirs: Vec<tempfile::TempDir>,
    message: usize,
    scroll: usize,
    raw_pager: Option<String>,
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
}

impl App {
    pub fn new(config: Config, read_only: bool, query: Option<String>) -> Result<Self> {
        let backend = Backend::new(config.notmuch_config.clone());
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
            backend,
            mailboxes,
            mailbox,
            mode: generated::INITIAL_MODE,
            previous: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            messages: Vec::new(),
            attachments: Vec::new(),
            attachment: 0,
            links: Vec::new(),
            link: 0,
            preview_dirs: Vec::new(),
            message: 0,
            scroll: 0,
            raw_pager: None,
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
        };
        app.refresh()?;
        generated::enter_screen(&mut app, generated::INITIAL_MODE)?;
        Ok(app)
    }

    pub fn update(&mut self, input: Input) -> Update {
        let result = match input {
            Input::Resize(width, height) => {
                self.width = width;
                self.height = height;
                Ok(())
            }
            Input::Key(event) => self.handle_key(event),
            Input::Tick if self.prompt.is_none() && self.prefix.is_empty() => {
                generated::tick(self, self.mode)
            }
            Input::Tick => Ok(()),
        };
        if let Err(error) = result {
            self.status = format!("{error:#}");
        }
        if self.quitting {
            Update::Exit
        } else if self.external.is_some() {
            Update::Suspend
        } else {
            Update::Continue(self.frame())
        }
    }

    fn handle_key(&mut self, event: KeyEvent) -> Result<()> {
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

    pub(crate) fn after(&mut self, next: Continuation) -> Result<()> {
        if self.external.is_some() {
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
        match action {
            Action::Move(amount) => self.move_cursor(amount),
            Action::Page(amount) => {
                self.move_cursor(amount * terminal::body_height(self.height, false) as isize)
            }
            Action::First => self.move_cursor(isize::MIN),
            Action::Last => self.move_cursor(isize::MAX),
            Action::OpenThread { prefer_tag, target } => self.open_thread(prefer_tag, target)?,
            Action::OpenMailbox => self.open_mailbox()?,
            Action::Message(by) => {
                self.raw_pager = None;
                self.message = self
                    .message
                    .saturating_add_signed(by)
                    .min(self.messages.len().saturating_sub(1));
                self.scroll = 0;
                self.load_current_copy()?;
            }
            Action::Back => self.back()?,
            Action::SkipOnBack(mode) => {
                if self.previous.last() == Some(&mode) {
                    self.previous.pop();
                }
            }
            Action::Quit => {
                ensure!(
                    self.draft.is_none(),
                    "open compose to send, postpone, or discard the retained draft"
                );
                self.quitting = true;
            }
            Action::View(id) => {
                let index = self
                    .mailboxes
                    .iter()
                    .position(|view| view.id == id)
                    .with_context(|| format!("mailbox {id} is unavailable"))?;
                self.switch(index)?;
            }
            Action::AccountFolder(account, folder) => {
                let index = self
                    .mailboxes
                    .iter()
                    .position(|view| view.account == Some(account) && view.folder == Some(folder))
                    .context("configured account mailbox is unavailable")?;
                self.switch(index)?;
            }
            Action::CycleView(amount) => {
                let index =
                    (self.mailbox as isize + amount).rem_euclid(self.mailboxes.len() as isize);
                self.switch(index as usize)?;
            }
            Action::Screen(mode) => self.enter(mode)?,
            Action::PrepareChooser { select_current } => {
                self.refresh_folders();
                self.chooser_filter.clear();
                self.chooser = if select_current { self.mailbox } else { 0 };
            }
            Action::Sidebar => self.sidebar = !self.sidebar,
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
            Action::ToggleTag(toggle, remove) => self.toggle_tag(toggle, remove)?,
            Action::StageMove { tag, remove } => self.stage_move(tag, remove)?,
            Action::MarkRead => {
                if !self.read_only && self.mode == Mode::Pager {
                    let id = self.current_message()?.id.clone();
                    self.backend.mark_read(&id)?;
                    self.messages[self.message]
                        .tags
                        .retain(|tag| tag != "unread");
                }
            }
            Action::ToggleUnread => {
                self.writable()?;
                if self.target_tagged {
                    self.toggle_tag("unread", &[])?;
                } else {
                    let message = self.target_message()?;
                    self.backend.tag(&message.id, "unread", &[])?;
                }
            }
            Action::Attachments => {
                let message = self.current_message()?;
                let duplicate = self.message_file(message)?.map(|(index, _)| index);
                self.attachments = self.backend.attachments(&message.id, duplicate)?;
                self.attachment = 0;
            }
            Action::OpenAttachment => {
                let (filename, bytes) = self.attachment_bytes()?;
                let directory = tempfile::tempdir()?;
                let path = directory.path().join(filename);
                save_private(&path, &bytes)?;
                self.preview_dirs.push(directory);
                self.external = Some(External::OpenPath(path));
            }
            Action::ShowLinks => {
                let message = self.target_message()?;
                let duplicate = self.message_file(&message)?.map(|(index, _)| index);
                self.links = self.backend.links(&message.id, duplicate)?;
                self.link = 0;
                if self.links.is_empty() {
                    self.status = "No links found".into();
                }
            }
            Action::OpenLink => {
                let link = self.links.get(self.link).context("no link selected")?;
                self.external = Some(External::OpenUrl(link.clone()));
            }
            Action::RawPager => {
                self.raw_pager = if self.raw_pager.is_some() {
                    None
                } else {
                    Some(
                        String::from_utf8_lossy(&self.raw_message(self.current_message()?)?)
                            .into_owned(),
                    )
                };
                self.scroll = 0;
            }
            Action::Reindex => {
                self.writable()?;
                self.backend.reindex()?;
            }
            Action::Refresh => self.refresh()?,
            Action::SyncIndex { context } => {
                self.writable()?;
                self.backend
                    .reindex()
                    .with_context(|| format!("{context}, but reindexing failed"))?;
                self.refresh()
                    .with_context(|| format!("{context}, but refreshing the mailbox failed"))?;
            }
            Action::MoveStaged(routes) => {
                self.writable()?;
                mail_moves::apply(&self.backend, &self.config, routes)?;
            }
            Action::ApplyMoves => {
                self.writable()?;
                if !self.config.move_command.is_empty() {
                    self.external = Some(External::Hook {
                        label: "Applying automatic move rules",
                        command: self.config.move_command.clone(),
                    });
                }
            }
            Action::ChooseDestination => self.choose_destination()?,
            Action::FileMessages => self.file_messages()?,
            Action::Sync => {
                self.writable()?;
                ensure!(
                    !self.config.sync_command.is_empty(),
                    "configure sync_command first"
                );
                self.external = Some(External::Hook {
                    label: "Synchronizing mail",
                    command: self.config.sync_command.clone(),
                });
            }
            Action::PrepareDraft { source, sender } => self.prepare_draft(source, sender)?,
            Action::Edit => self.edit()?,
            Action::Postpone(folder) => self.postpone(folder)?,
            Action::ClearDraft => self.draft = None,
            Action::Status(message) => self.status = message.into(),
            Action::Send { sent_copy } => {
                self.writable()?;
                self.external = Some(External::Send { sent_copy });
            }
            Action::OpenBrowser => {
                let message = self.target_message()?;
                let raw = self.raw_message(&message)?;
                ensure!(
                    !self.config.browser_command.is_empty(),
                    "configure browser_command for raw message viewing"
                );
                self.external = Some(External::Browser(self.config.browser_command.clone(), raw));
            }
        }
        Ok(())
    }

    fn writable(&self) -> Result<()> {
        ensure!(!self.read_only, "Carta is running in read-only mode");
        Ok(())
    }

    fn query(&self) -> String {
        if self.limit.is_empty() {
            return self.mailboxes[self.mailbox].query.clone();
        }
        format!(
            "({}) AND ({})",
            self.mailboxes[self.mailbox].query, self.limit
        )
    }

    fn refresh(&mut self) -> Result<()> {
        let selected = self.rows.get(self.selected).map(|row| row.id.clone());
        self.rows = self.backend.search(&self.query())?;
        self.selected = selected
            .and_then(|id| self.rows.iter().position(|row| row.id == id))
            .unwrap_or_else(|| self.selected.min(self.rows.len().saturating_sub(1)));
        self.tagged
            .retain(|id| self.rows.iter().any(|row| &row.id == id));
        Ok(())
    }

    fn switch(&mut self, index: usize) -> Result<()> {
        let rows = self.backend.search(&self.mailboxes[index].query)?;
        self.mailbox = index;
        self.rows = rows;
        self.selected = 0;
        self.limit.clear();
        self.tagged.clear();
        self.target_tagged = false;
        self.previous.clear();
        self.mode = generated::INITIAL_MODE;
        self.scroll = 0;
        generated::enter_screen(self, self.mode)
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

    fn scoped_messages(&self) -> Result<Vec<Message>> {
        let thread = self.selected_thread()?;
        let ids: BTreeSet<_> = self
            .backend
            .message_ids(&format!("({}) AND {thread}", self.query()))?
            .into_iter()
            .collect();
        Ok(self
            .backend
            .thread(thread)?
            .into_iter()
            .filter(|message| ids.contains(&message.id))
            .collect())
    }

    fn target_message(&self) -> Result<Message> {
        if self.mode == Mode::Pager {
            return Ok(self.current_message()?.clone());
        }
        let message = self
            .scoped_messages()?
            .into_iter()
            .last()
            .context("no messages match this view")?;
        self.load_copy(message)
    }

    fn load_current_copy(&mut self) -> Result<()> {
        let copy = self.load_copy(self.current_message()?.clone())?;
        self.messages[self.message] = copy;
        Ok(())
    }

    fn load_copy(&self, message: Message) -> Result<Message> {
        if message.files.len() <= 1 {
            return Ok(message);
        }
        let duplicate = self.message_file(&message)?.map(|(index, _)| index);
        self.backend.message(&message.id, duplicate)
    }

    fn message_file(&self, message: &Message) -> Result<Option<(usize, PathBuf)>> {
        let Some(root) = &self.config.mail_root else {
            return Ok(None);
        };
        let files = self.backend.message_files(&message.id)?;
        let mailbox = &self.mailboxes[self.mailbox];
        let account = self.account_for(Some(message));
        let exact = mailbox.physical.as_deref().or_else(|| {
            mailbox.folder.and_then(|folder| {
                account.and_then(|index| self.config.accounts[index].folder(folder))
            })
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
        let account = &self.config.accounts[index];
        Ok(files
            .into_iter()
            .enumerate()
            .find(|(_, file)| account_owns(root, account, file)))
    }

    fn raw_message(&self, message: &Message) -> Result<Vec<u8>> {
        match self.message_file(message)? {
            Some((_, path)) => fs::read(path).context("read selected Maildir file"),
            None => self.backend.raw(&message.id),
        }
    }

    fn attachment_bytes(&self) -> Result<(String, Vec<u8>)> {
        let message = self.current_message()?;
        let attached = self
            .attachments
            .get(self.attachment)
            .context("no attachment selected")?;
        let duplicate = self.message_file(message)?.map(|(index, _)| index);
        Ok((
            safe_basename(&attached.name),
            self.backend
                .attachment(&message.id, duplicate, attached.part)?,
        ))
    }

    pub(crate) fn matches(&self, condition: Condition) -> bool {
        match condition {
            Condition::WritableFolder(folder) => {
                !self.read_only && self.mailboxes[self.mailbox].folder == Some(folder)
            }
            Condition::HasDraft => self.draft.is_some(),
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

    fn stored_draft(
        &self,
        mut message: Message,
        account: usize,
        role: Folder,
    ) -> Result<DraftSession> {
        let (duplicate, path) = self
            .message_file(&message)?
            .context("select a physical Drafts mailbox")?;
        let root = self
            .config
            .mail_root
            .as_ref()
            .context("configure mail_root for Drafts")?;
        let folder = self.config.accounts[account]
            .folder(role)
            .context("configure a Drafts folder")?;
        let expected = fs::canonicalize(root.join(folder)).context("resolve Drafts folder")?;
        ensure!(
            mail_moves::physical_folder(&path).as_deref() == Some(expected.as_path()),
            "selected message has no file in that Drafts folder"
        );
        let source = operations::MaildirSource::open(&path)?;
        let raw = source.read_text()?;
        if message.files.len() > 1 {
            message = self.backend.message(&message.id, Some(duplicate))?;
        }
        let Some((text, expected)) = crate::draft::editable_attachment_draft(&raw, &message.body)?
        else {
            return Ok(DraftSession::new(account, raw).with_source(source));
        };
        let attachments = self.backend.attachments(&message.id, Some(duplicate))?;
        ensure!(
            attachments.len() == expected,
            "saved draft declares {expected} attachments but Notmuch decoded {}",
            attachments.len()
        );
        let attachments = attachments
            .into_iter()
            .map(|part| {
                Ok(OutgoingAttachment {
                    bytes: self
                        .backend
                        .attachment(&message.id, Some(duplicate), part.part)?,
                    name: part.name,
                    content_type: part.kind,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        source.ensure_current()?;
        let mut draft = DraftSession::new(account, text).with_source(source);
        draft.restore_attachments(attachments)?;
        Ok(draft)
    }

    fn open_thread(&mut self, prefer_tag: &str, target: Mode) -> Result<()> {
        let messages = self.scoped_messages()?;
        ensure!(!messages.is_empty(), "no messages match this view");
        self.message = messages
            .iter()
            .position(|message| message.tags.iter().any(|tag| tag == prefer_tag))
            .unwrap_or(messages.len() - 1);
        self.messages = messages;
        self.load_current_copy()?;
        self.raw_pager = None;
        self.enter(target)
    }

    fn enter(&mut self, mode: Mode) -> Result<()> {
        self.previous.push(self.mode);
        self.mode = mode;
        self.scroll = 0;
        generated::enter_screen(self, mode)
    }

    fn refresh_folders(&mut self) {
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
        append_discovered(&self.config, &mut self.mailboxes);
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
        self.scroll = 0;
        generated::go_back(self, from, previous)
    }

    fn move_cursor(&mut self, by: isize) {
        let content = generated::screen(self.mode).1;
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
                let limit = self
                    .text_lines()
                    .len()
                    .saturating_sub(terminal::body_height(self.height, false));
                self.scroll = self.scroll.saturating_add_signed(by).min(limit);
                return;
            }
        };
        *cursor = cursor
            .saturating_add_signed(by)
            .min(length.saturating_sub(1));
    }

    fn targeted_ids(&mut self) -> Result<BTreeSet<String>> {
        let mut ids = BTreeSet::new();
        if std::mem::take(&mut self.target_tagged) {
            for thread in &self.tagged {
                ids.extend(
                    self.backend
                        .message_ids(&format!("({}) AND {thread}", self.query()))?,
                );
            }
        } else if self.mode == Mode::Pager {
            ids.insert(self.current_message()?.id.clone());
        } else {
            ids.extend(self.backend.message_ids(&format!(
                "({}) AND {}",
                self.query(),
                self.selected_thread()?
            ))?);
        }
        ensure!(!ids.is_empty(), "no matching messages");
        Ok(ids)
    }

    fn selected_inbox(&self) -> Option<&str> {
        let mailbox = &self.mailboxes[self.mailbox];
        let path = mailbox.physical.as_deref()?;
        let account = &self.config.accounts[mailbox.account?];
        (path == account.inbox).then_some(path)
    }

    fn stage_move(&mut self, toggle: &str, remove: &[&str]) -> Result<()> {
        self.writable()?;
        let view = &self.mailboxes[self.mailbox];
        ensure!(
            (view.physical.is_none() && view.folder.is_none_or(|role| role == Folder::Inbox))
                || self.selected_inbox().is_some(),
            "stage moves from an Inbox, or use l to move the selected file"
        );
        let targets = self.targeted_ids()?;
        mail_moves::stage(
            &self.backend,
            &self.config,
            &targets,
            self.selected_inbox(),
            toggle,
            remove,
            generated::MOVE_ROUTES,
        )?;
        self.refresh_pager_tags()
    }

    fn toggle_tag(&mut self, toggle: &str, remove: &[&str]) -> Result<()> {
        self.writable()?;
        for id in self.targeted_ids()? {
            let staged = self.backend.message_tags(&id)?;
            let mut to_remove = remove.to_vec();
            to_remove.extend(staged.iter().filter_map(|mark| {
                let route = mail_moves::scoped_route(mark)?;
                (remove.contains(&route)
                    && self
                        .selected_inbox()
                        .is_none_or(|inbox| *mark == mail_moves::scoped_tag(inbox, route)))
                .then_some(mark.as_str())
            }));
            let add = if staged.iter().any(|tag| tag == toggle) {
                to_remove.push(toggle);
                &[][..]
            } else {
                std::slice::from_ref(&toggle)
            };
            self.backend.update_tags(&id, add, &to_remove)?;
        }
        self.refresh_pager_tags()
    }

    fn refresh_pager_tags(&mut self) -> Result<()> {
        if generated::screen(self.mode).1 == Content::Message
            && let Some(message) = self.messages.get_mut(self.message)
        {
            message.tags = self.backend.message_tags(&message.id)?;
        }
        Ok(())
    }

    fn tag_badges(&self, tags: &[String]) -> String {
        let inbox = self.selected_inbox();
        let badges = generated::tag_badges(self.mode)
            .iter()
            .filter_map(|badge| {
                let selected = inbox.map(|inbox| mail_moves::scoped_tag(inbox, badge.tag));
                let marked = tags.iter().any(|tag| {
                    tag == badge.tag
                        || match &selected {
                            Some(scoped) => tag == scoped,
                            None => mail_moves::scoped_route(tag) == Some(badge.tag),
                        }
                });
                marked.then_some(badge.label)
            })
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
        let mut sources = Vec::new();
        for id in self.targeted_ids()? {
            let message = self.backend.message(&id, None)?;
            let path = self
                .message_file(&message)?
                .context("select a physical copy before moving this message")?
                .1;
            sources.push(operations::MaildirSource::open(&path)?);
        }
        self.filing_sources = sources;
        Ok(())
    }

    fn file_messages(&mut self) -> Result<()> {
        let (_, selected) = self
            .chooser_mailboxes(true)
            .nth(self.chooser)
            .context("choose a destination folder")?;
        let folder = selected
            .physical
            .as_deref()
            .context("choose a physical folder")?;
        let root = self
            .config
            .mail_root
            .as_ref()
            .context("configure mail_root")?;
        let destination = folders::filing_destination(root, folder, selected.discovered)?;
        let status = format!("Moved to {folder}");
        while let Some(source) = self.filing_sources.last() {
            source.move_to(&destination)?;
            self.filing_sources.pop();
        }
        self.status = status;
        Ok(())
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
                let old = std::mem::replace(&mut self.limit, value.trim().into());
                if let Err(error) = self.refresh() {
                    self.limit = old;
                    return Err(error);
                }
            }
            TextInput::FilterMailboxes => {
                self.chooser_filter = value.trim().to_lowercase();
                self.chooser = 0;
            }
            kind @ (TextInput::SaveRaw | TextInput::SaveAttachment) => {
                let raw = match kind {
                    TextInput::SaveRaw => self.raw_message(&self.target_message()?)?,
                    _ => self.attachment_bytes()?.1,
                };
                let path = PathBuf::from(value);
                save_private(&path, &raw)?;
                self.status = format!("Saved {}", path.display());
            }
            TextInput::AttachFile => {
                self.writable()?;
                let draft = self.draft.as_mut().context("no draft")?;
                draft.attach_path(std::path::Path::new(&value))?;
            }
            TextInput::RemoveAttachment => {
                self.writable()?;
                let index = value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .context("enter an attachment number from the draft")?;
                self.draft
                    .as_mut()
                    .context("no draft")?
                    .remove_attachment(index)?;
            }
        }
        Ok(())
    }

    fn unique_owner(&self, message: &Message) -> Option<usize> {
        let root = self.config.mail_root.as_ref()?;
        let mut matches = self
            .config
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, account)| {
                message
                    .files
                    .iter()
                    .any(|file| account_owns(root, account, file))
            });
        let first = matches.next()?.0;
        matches.next().is_none().then_some(first)
    }

    fn account_for(&self, message: Option<&Message>) -> Option<usize> {
        self.mailboxes[self.mailbox]
            .account
            .or_else(|| message.and_then(|message| self.unique_owner(message)))
            .or_else(|| (self.config.accounts.len() == 1).then_some(0))
    }

    fn sender(&self, rules: &[SenderRule], message: Option<&Message>) -> Result<usize> {
        rules
            .iter()
            .find_map(|rule| match rule {
                SenderRule::SelectedMailbox => self.mailboxes[self.mailbox].account,
                SenderRule::UniqueMessageFolder => self.unique_owner(message?),
                SenderRule::OnlyAccount => (self.config.accounts.len() == 1).then_some(0),
                SenderRule::FirstAccount => (!self.config.accounts.is_empty()).then_some(0),
            })
            .context("select a physical account mailbox to choose a sender")
    }

    fn prepare_draft(&mut self, source: DraftSource, rules: &[SenderRule]) -> Result<()> {
        self.writable()?;
        ensure!(
            self.draft.is_none(),
            "a draft is open. Send or postpone it first"
        );
        let message = match source {
            DraftSource::New => None,
            DraftSource::Stored(_) => {
                Some(self.scoped_messages()?.pop().context("draft is missing")?)
            }
            _ => Some(self.target_message()?),
        };
        let account = self.sender(rules, message.as_ref())?;
        let address = &self.config.accounts[account].address;
        let draft = match (source, message) {
            (DraftSource::New, _) => DraftSession::new(account, crate::draft::new_message(address)),
            (DraftSource::Stored(role), Some(message)) => {
                self.stored_draft(message, account, role)?
            }
            (DraftSource::Reply { all }, Some(message)) => {
                let duplicate = self.message_file(&message)?.map(|(index, _)| index);
                let reply = self.backend.reply_duplicate(&message.id, all, duplicate)?;
                DraftSession::new(account, set_from(&String::from_utf8(reply)?, address))
            }
            (DraftSource::Forward { introduction }, Some(message)) => {
                let text = format!(
                    "To: \nSubject: Fwd: {}\n\n{introduction}\nFrom: {}\n\n{}",
                    one_line(&message.subject),
                    one_line(&message.from),
                    message.body
                );
                DraftSession::new(account, text)
            }
            _ => anyhow::bail!("no message selected"),
        };
        self.draft = Some(draft);
        Ok(())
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
        self.external = Some(External::Edit(draft.editor_job(editor)?));
        Ok(())
    }

    fn postpone(&mut self, folder: Folder) -> Result<()> {
        self.writable()?;
        let draft = self.draft.as_ref().context("no draft")?;
        let account = &self.config.accounts[draft.account];
        let root = self
            .config
            .mail_root
            .as_ref()
            .context("configure mail_root")?;
        let name = account
            .folder(folder)
            .context("configure a Drafts folder")?;
        draft.postpone(&folders::filing_destination(root, name, false)?)?;
        Ok(())
    }

    fn send(&mut self, sent_copy: Folder) -> Result<()> {
        let draft = self.draft.as_mut().context("no draft")?;
        if draft.finish_accepted()? {
            return Ok(());
        }
        let account = &self.config.accounts[draft.account];
        let copy = if account.copy_sent {
            let root = self
                .config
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

    pub fn run_external(&mut self) {
        let mut result = match self.external.take() {
            Some(External::Hook { label, command }) => {
                eprintln!("Carta · {label}");
                run_hook(label, &command, self.config.notmuch_config.as_deref())
            }
            Some(External::Send { sent_copy }) => {
                eprintln!("Carta · Sending message");
                self.send(sent_copy)
            }
            Some(External::OpenPath(path)) => operations::open_path(&path),
            Some(External::OpenUrl(url)) => operations::open_url(&url),
            Some(External::Edit(job)) => job.finish().map(|text| {
                if let Some(draft) = &mut self.draft {
                    draft.text = text;
                }
            }),
            Some(External::Browser(command, raw)) => {
                let (program, args) = command.split_first().expect("validated browser command");
                operations::pipe(program, args, &raw).map(|_| ())
            }
            None => Ok(()),
        };
        while result.is_ok() && self.external.is_none() {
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

    fn text_lines(&self) -> Vec<String> {
        let view = generated::screen(self.mode).1;
        let content = if view == Content::Message && self.raw_pager.is_some() {
            self.raw_pager.clone().unwrap_or_default()
        } else {
            match view {
                Content::Message => self
                    .current_message()
                    .map(|message| {
                        format!(
                            "From: {}\nSubject: {}{}\nMessage {}/{}\n\n{}",
                            one_line(&message.from),
                            one_line(&message.subject),
                            self.tag_badges(&message.tags),
                            self.message + 1,
                            self.messages.len(),
                            message.body
                        )
                    })
                    .unwrap_or_default(),
                Content::Draft => self
                    .draft
                    .as_ref()
                    .map(|draft| {
                        let mut text = draft.text.clone();
                        for (index, name) in draft.attachment_names().enumerate() {
                            if !text.ends_with('\n') {
                                text.push('\n');
                            }
                            text.push_str(&format!("Attachment {}: {}", index + 1, one_line(name)));
                        }
                        text
                    })
                    .unwrap_or_default(),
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
            }
        };
        let width = terminal::content_width(self.width, self.sidebar);
        content
            .split('\n')
            .flat_map(|line| terminal::wrap_line(line, width))
            .collect()
    }

    pub fn frame(&self) -> Frame {
        let mailbox = &self.mailboxes[self.mailbox];
        let (heading, content) = generated::screen(self.mode);
        let title = match content {
            Content::Threads => format!(
                "{} · {} · {} threads",
                heading,
                mailbox.title,
                self.rows.len()
            ),
            Content::Draft => self.draft.as_ref().map_or_else(
                || heading.to_owned(),
                |draft| format!("{} · {}", heading, self.config.accounts[draft.account].name),
            ),
            _ => heading.into(),
        };
        let (lines, selected) = match content {
            Content::Threads => (
                self.rows
                    .iter()
                    .map(|row| {
                        let unread = if row.tags.iter().any(|tag| tag == "unread") {
                            "*"
                        } else {
                            " "
                        };
                        let tagged = if self.tagged.contains(&row.id) {
                            "+"
                        } else {
                            " "
                        };
                        format!(
                            "{tagged}{unread} {}  {}{}",
                            one_line(&row.authors),
                            one_line(&row.subject),
                            self.tag_badges(&row.tags)
                        )
                    })
                    .collect(),
                Some(self.selected),
            ),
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
            _ => (self.text_lines(), None),
        };
        let prompt = self.prompt.as_ref().map(|(prompt, text)| {
            let (label, _) = generated::prompt(*prompt);
            format!("{label}: {text}")
        });
        let help = generated::help(self.mode)
            .iter()
            .filter(|(key, _)| key.len() <= 2)
            .take(7)
            .map(|(key, label)| format!("{key} {label}"))
            .collect::<Vec<_>>()
            .join("  ");
        let status = if !self.prefix.is_empty() {
            format!("Key sequence: {:?}", self.prefix)
        } else if !self.status.is_empty() {
            self.status.clone()
        } else if self.read_only {
            "Read only".into()
        } else {
            String::new()
        };
        Frame {
            title,
            lines,
            selected,
            status,
            help,
            prompt,
            scroll: self.scroll,
            sidebar: if self.sidebar {
                self.mailboxes
                    .iter()
                    .enumerate()
                    .map(|(index, view)| {
                        let mark = if index == self.mailbox { "› " } else { "  " };
                        format!("{mark}{}", view.title)
                    })
                    .collect()
            } else {
                Vec::new()
            },
        }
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

fn set_from(text: &str, address: &str) -> String {
    let mut output = format!("From: {address}\n");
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
    if clean.trim().is_empty() || matches!(clean.as_str(), "." | "..") {
        "attachment".into()
    } else {
        clean
    }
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

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn run_hook(name: &str, command: &[String], config: Option<&std::path::Path>) -> Result<()> {
    let (program, args) = command
        .split_first()
        .with_context(|| format!("configure {name} first"))?;
    operations::pipe_with_notmuch_config(program, args, &[], config)?;
    Ok(())
}

fn mailboxes(config: &Config) -> Vec<Mailbox> {
    let mut mailboxes = Vec::new();
    for view in generated::VIEWS {
        let folders = config
            .accounts
            .iter()
            .filter_map(|account| account.folder(view.folder))
            .map(folder_query)
            .collect::<Vec<_>>();
        if folders.is_empty() && !(config.accounts.is_empty() && view.folder == Folder::Inbox) {
            continue;
        }
        let mut query = if folders.is_empty() {
            "*".into()
        } else {
            format!("({})", folders.join(" OR "))
        };
        if !view.filter.is_empty() {
            query = format!("{query} AND ({})", view.filter);
        }
        mailboxes.push(Mailbox {
            id: view.id.into(),
            title: view.title.into(),
            query,
            account: None,
            folder: Some(view.folder),
            physical: None,
            discovered: false,
        });
    }
    for (index, account) in config.accounts.iter().enumerate() {
        for view in generated::VIEWS
            .iter()
            .filter(|view| view.filter.is_empty())
        {
            if let Some(folder) = account.folder(view.folder) {
                mailboxes.push(Mailbox {
                    id: format!("{}:{}", account.name, view.id),
                    title: format!("{} · {}", account.name, view.title),
                    query: folder_query(folder),
                    account: Some(index),
                    folder: Some(view.folder),
                    physical: Some(folder.to_owned()),
                    discovered: false,
                });
            }
        }
    }
    append_discovered(config, &mut mailboxes);
    mailboxes
}

fn append_discovered(config: &Config, mailboxes: &mut Vec<Mailbox>) {
    if let Some(root) = &config.mail_root {
        let listed: BTreeSet<_> = mailboxes
            .iter()
            .filter_map(|view| view.physical.clone())
            .collect();
        for name in folders::discover(root)
            .into_iter()
            .filter(|name| !listed.contains(name))
        {
            mailboxes.push(Mailbox {
                id: String::new(),
                title: name.clone(),
                query: folder_query(&name),
                account: folders::owner(&name, &config.accounts),
                folder: None,
                physical: Some(name),
                discovered: true,
            });
        }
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
