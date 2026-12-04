use crate::generated::Lookup;
use crate::{
    backend::{Attachment, Backend, Message, Row},
    compose::{DraftSession, EditorJob},
    config::{Config, folder_query},
    generated, mail_moves, operations,
    terminal::{self, Frame, Input, Update},
};
use anyhow::{Context, Result, ensure};
use carta_codegen::{Action, Folder, Key, Mode};
use iocraft::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::{collections::BTreeSet, fs, path::PathBuf};

struct Mailbox {
    id: String,
    title: String,
    query: String,
    account: Option<usize>,
    folder: Option<Folder>,
}

enum Prompt {
    Limit,
    SaveRaw,
    SaveAttachment,
    ConfirmSend,
    ConfirmDiscard,
}

enum External {
    Edit(EditorJob),
    Browser(Vec<String>, Vec<u8>),
    OpenPath(PathBuf),
    Hook {
        label: &'static str,
        command: Vec<String>,
    },
    Send,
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
    preview_dirs: Vec<tempfile::TempDir>,
    message: usize,
    scroll: usize,
    raw_pager: Option<String>,
    chooser: usize,
    filing_sources: Vec<operations::MaildirSource>,
    sidebar: bool,
    limit: String,
    status: String,
    prefix: Vec<Key>,
    tagged: BTreeSet<String>,
    target_tagged: bool,
    prompt: Option<(Prompt, String)>,
    draft: Option<DraftSession>,
    read_only: bool,
    quitting: bool,
    external: Option<External>,
    continuation: Option<Continuation>,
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
            mode: Mode::Index,
            previous: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            messages: Vec::new(),
            attachments: Vec::new(),
            attachment: 0,
            preview_dirs: Vec::new(),
            message: 0,
            scroll: 0,
            raw_pager: None,
            chooser: 0,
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
            continuation: None,
            width: 80,
            height: 24,
        };
        app.refresh()?;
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
            self.continuation = Some(next);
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
            Action::Open => self.open()?,
            Action::Message(by) => {
                self.raw_pager = None;
                self.message = self
                    .message
                    .saturating_add_signed(by)
                    .min(self.messages.len().saturating_sub(1));
                self.scroll = 0;
                self.load_current_copy()?;
            }
            Action::Back => self.back(),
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
            Action::Screen(mode) => self.enter(mode),
            Action::Sidebar => self.sidebar = !self.sidebar,
            Action::Limit => self.prompt = Some((Prompt::Limit, self.limit.clone())),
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
                self.enter(Mode::Attachments);
            }
            Action::OpenAttachment => {
                let (filename, bytes) = self.attachment_bytes()?;
                let directory = tempfile::tempdir()?;
                let path = directory.path().join(filename);
                save_private(&path, &bytes)?;
                self.preview_dirs.push(directory);
                self.external = Some(External::OpenPath(path));
            }
            Action::SaveAttachment => {
                let attachment = self
                    .attachments
                    .get(self.attachment)
                    .context("no attachment selected")?;
                self.prompt = Some((Prompt::SaveAttachment, safe_basename(&attachment.name)));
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
            Action::Compose => self.start_draft(None)?,
            Action::Reply(all) => {
                let message = self.target_message()?;
                let account = self
                    .account_for(Some(&message))
                    .context("choose a physical account mailbox to reply")?;
                let duplicate = self.message_file(&message)?.map(|(index, _)| index);
                let reply = self.backend.reply_duplicate(&message.id, all, duplicate)?;
                let text = set_from(
                    &String::from_utf8(reply)?,
                    &self.config.accounts[account].address,
                );
                self.start_draft(Some((message, text)))?;
            }
            Action::Forward => {
                let message = self.target_message()?;
                let text = format!(
                    "To: \nSubject: Fwd: {}\n\n---------- Forwarded message ----------\nFrom: {}\n\n{}",
                    one_line(&message.subject),
                    one_line(&message.from),
                    message.body
                );
                self.start_draft(Some((message, text)))?;
            }
            Action::Edit => self.edit()?,
            Action::Postpone => self.postpone()?,
            Action::Discard => self.prompt = Some((Prompt::ConfirmDiscard, String::new())),
            Action::Send => {
                self.writable()?;
                self.prompt = Some((Prompt::ConfirmSend, String::new()));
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
            Action::SaveRaw => self.prompt = Some((Prompt::SaveRaw, String::new())),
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
        self.mode = Mode::Index;
        self.scroll = 0;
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
        let exact = mailbox.folder.and_then(|folder| {
            account.and_then(|index| self.config.accounts[index].folder(folder))
        });
        if let Some(expected) = exact.and_then(|folder| fs::canonicalize(root.join(folder)).ok()) {
            if let Some(found) = files.iter().enumerate().find(|(_, file)| {
                mail_moves::physical_folder(file).is_some_and(|folder| folder == expected)
            }) {
                return Ok(Some((found.0, found.1.clone())));
            }
        }
        ensure!(
            mailbox.account.is_none(),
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

    fn open(&mut self) -> Result<()> {
        if self.mode == Mode::Views {
            return self.switch(self.chooser);
        }
        let messages = self.scoped_messages()?;
        ensure!(!messages.is_empty(), "no messages match this view");
        if !self.read_only && self.mailboxes[self.mailbox].folder == Some(Folder::Drafts) {
            let message = messages.last().context("draft is missing")?;
            let source = self
                .message_file(message)?
                .context("select a physical Drafts mailbox")?
                .1;
            let root = self
                .config
                .mail_root
                .as_ref()
                .context("configure mail_root for Drafts")?;
            let account = self
                .account_for(Some(message))
                .context("select a physical Drafts mailbox")?;
            let folder = self.config.accounts[account]
                .drafts
                .as_ref()
                .context("configure a Drafts folder")?;
            ensure!(
                source.parent().and_then(std::path::Path::parent)
                    == Some(root.join(folder).as_path()),
                "selected message has no file in that Drafts folder"
            );
            let source = operations::MaildirSource::open(&source)?;
            let raw = source.read_text()?;
            return self.open_draft(Some((message.clone(), raw)), Some(source));
        }
        self.message = messages
            .iter()
            .position(|message| message.tags.iter().any(|tag| tag == "unread"))
            .unwrap_or(messages.len() - 1);
        self.messages = messages;
        self.load_current_copy()?;
        self.raw_pager = None;
        self.enter(Mode::Pager);
        Ok(())
    }

    fn enter(&mut self, mode: Mode) {
        self.previous.push(self.mode);
        self.mode = mode;
        self.scroll = 0;
        if mode == Mode::Views {
            self.chooser = self.mailbox;
        }
    }

    fn back(&mut self) {
        let old = self.mode;
        if let Some(previous) = self.previous.pop() {
            self.mode = previous;
            self.scroll = 0;
        }
        if old == Mode::Pager && self.mode == Mode::Index {
            if let Err(error) = self.refresh() {
                self.status = error.to_string();
            }
        }
        if old == Mode::Compose && self.mode != Mode::Compose {
            self.status = "Draft retained. Open compose to resume.".into();
        }
    }

    fn move_cursor(&mut self, by: isize) {
        let destinations = self
            .mailboxes
            .iter()
            .filter(|mailbox| mailbox.account.is_some())
            .count();
        let (cursor, length) = match self.mode {
            Mode::Index => (&mut self.selected, self.rows.len()),
            Mode::Views => (&mut self.chooser, self.mailboxes.len()),
            Mode::FileTo => (&mut self.chooser, destinations),
            Mode::Attachments => (&mut self.attachment, self.attachments.len()),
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

    fn toggle_tag(&mut self, toggle: &str, remove: &[&str]) -> Result<()> {
        self.writable()?;
        let targets = self.targeted_ids()?;
        if generated::is_move_tag(toggle) {
            for id in &targets {
                mail_moves::check_scope(&self.backend, &self.config, id)?;
            }
        }
        for id in targets {
            self.backend.tag(&id, toggle, remove)?;
        }
        Ok(())
    }

    fn destinations(&self) -> impl Iterator<Item = &Mailbox> {
        self.mailboxes.iter().filter(|view| view.account.is_some())
    }

    fn choose_destination(&mut self) -> Result<()> {
        self.writable()?;
        ensure!(
            self.destinations().next().is_some(),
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
        self.chooser = 0;
        self.enter(Mode::FileTo);
        Ok(())
    }

    fn file_messages(&mut self) -> Result<()> {
        let selected = self
            .destinations()
            .nth(self.chooser)
            .context("choose a destination folder")?;
        let account = &self.config.accounts[selected.account.expect("physical view has account")];
        let folder = account
            .folder(selected.folder.expect("physical view has folder"))
            .context("folder disappeared")?;
        let destination = self
            .config
            .mail_root
            .as_ref()
            .context("configure mail_root")?
            .join(folder);
        while let Some(source) = self.filing_sources.last() {
            source.move_to(&destination)?;
            self.filing_sources.pop();
        }
        if self.previous.last() == Some(&Mode::Pager) {
            self.previous.pop();
        }
        self.status = format!("Moved to {folder}");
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
                match prompt {
                    Prompt::Limit => {
                        let old = std::mem::replace(&mut self.limit, text.trim().into());
                        if let Err(error) = self.refresh() {
                            self.limit = old;
                            return Err(error);
                        }
                    }
                    kind @ (Prompt::SaveRaw | Prompt::SaveAttachment) => {
                        let raw = match kind {
                            Prompt::SaveRaw => self.raw_message(&self.target_message()?)?,
                            _ => self.attachment_bytes()?.1,
                        };
                        let path = PathBuf::from(text);
                        save_private(&path, &raw)?;
                        self.status = format!("Saved {}", path.display());
                    }
                    Prompt::ConfirmSend if text == "yes" => self.external = Some(External::Send),
                    Prompt::ConfirmSend => self.status = "Send cancelled".into(),
                    Prompt::ConfirmDiscard if text == "discard" => {
                        self.draft = None;
                        self.back();
                        self.status = "Editor session discarded".into();
                    }
                    Prompt::ConfirmDiscard => self.status = "Discard cancelled".into(),
                }
            }
            (_, _, KeyCode::Backspace) => {
                text.pop();
            }
            (_, Some(Key::Char(ch)), _) if !ch.is_control() => text.push(ch),
            _ => {}
        }
        Ok(())
    }

    fn account_for(&self, message: Option<&Message>) -> Option<usize> {
        if let Some(account) = self.mailboxes[self.mailbox].account {
            return Some(account);
        }
        if let (Some(root), Some(message)) = (&self.config.mail_root, message) {
            let matches: Vec<_> = self
                .config
                .accounts
                .iter()
                .enumerate()
                .filter(|(_, account)| {
                    message
                        .files
                        .iter()
                        .any(|file| account_owns(root, account, file))
                })
                .map(|(index, _)| index)
                .collect();
            if matches.len() == 1 {
                return Some(matches[0]);
            }
            if matches.len() > 1 {
                return None;
            }
        }
        (message.is_none() || self.config.accounts.len() == 1)
            .then_some(0)
            .filter(|_| !self.config.accounts.is_empty())
    }

    fn start_draft(&mut self, source: Option<(Message, String)>) -> Result<()> {
        self.open_draft(source, None)
    }

    fn open_draft(
        &mut self,
        source: Option<(Message, String)>,
        file: Option<operations::MaildirSource>,
    ) -> Result<()> {
        self.writable()?;
        if self.draft.is_some() {
            ensure!(
                source.is_none(),
                "a draft is open. Send or postpone it first"
            );
            self.enter(Mode::Compose);
            return Ok(());
        }
        let index = self
            .account_for(source.as_ref().map(|(message, _)| message))
            .context("select a physical account mailbox to choose a sender")?;
        let account = &self.config.accounts[index];
        let text = source
            .map(|(_, text)| text)
            .unwrap_or_else(|| crate::draft::new_message(&account.address));
        let draft = DraftSession::new(index, text);
        self.draft = Some(if let Some(file) = file {
            draft.with_source(file)
        } else {
            draft
        });
        self.enter(Mode::Compose);
        self.edit()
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

    fn postpone(&mut self) -> Result<()> {
        self.writable()?;
        let draft = self.draft.as_ref().context("no draft")?;
        let account = &self.config.accounts[draft.account];
        let folder = self
            .config
            .mail_root
            .as_ref()
            .context("configure mail_root")?
            .join(
                account
                    .drafts
                    .as_ref()
                    .context("configure a Drafts folder")?,
            );
        draft.postpone(&folder)?;
        self.draft = None;
        self.back();
        self.status = "Draft saved".into();
        self.backend.reindex()?;
        self.refresh()?;
        Ok(())
    }

    fn send(&mut self) -> Result<()> {
        let draft = self.draft.as_mut().context("no draft")?;
        let account = &self.config.accounts[draft.account];
        let copy = if account.copy_sent {
            Some(
                self.config
                    .mail_root
                    .as_ref()
                    .context("configure mail_root for Sent copies")?
                    .join(account.sent.as_ref().context("configure a Sent folder")?),
            )
        } else {
            None
        };
        draft.submit(account, copy.as_deref())?;
        self.draft = None;
        self.back();
        self.status = "Message sent".into();
        self.backend
            .reindex()
            .context("message sent, but reindexing Maildir failed")?;
        self.refresh()
            .context("message sent, but refreshing the mailbox failed")
    }

    pub fn run_external(&mut self) {
        let result = match self.external.take() {
            Some(External::Hook { label, command }) => {
                eprintln!("Carta · {label}");
                run_hook(label, &command, self.config.notmuch_config.as_deref())
            }
            Some(External::Send) => {
                eprintln!("Carta · Sending message");
                self.send()
            }
            Some(External::OpenPath(path)) => operations::open_path(&path),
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
        let next = self.continuation.take();
        if let Err(error) = result.and_then(|()| next.map_or(Ok(()), |step| step(self))) {
            self.status = format!("{error:#}");
        }
    }

    fn text_lines(&self) -> Vec<String> {
        let content = if self.mode == Mode::Pager && self.raw_pager.is_some() {
            self.raw_pager.clone().unwrap_or_default()
        } else {
            match self.mode {
                Mode::Pager => self
                    .current_message()
                    .map(|message| {
                        format!(
                            "From: {}\nSubject: {}\nMessage {}/{}\n\n{}",
                            one_line(&message.from),
                            one_line(&message.subject),
                            self.message + 1,
                            self.messages.len(),
                            message.body
                        )
                    })
                    .unwrap_or_default(),
                Mode::Compose => self
                    .draft
                    .as_ref()
                    .map(|draft| draft.text.clone())
                    .unwrap_or_default(),
                Mode::Help => {
                    let mode = self.previous.last().copied().unwrap_or(Mode::Index);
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
        let title = match self.mode {
            Mode::Index => format!("Carta · {} · {} threads", mailbox.title, self.rows.len()),
            Mode::Pager => "Carta · Message".into(),
            Mode::Compose => self
                .draft
                .as_ref()
                .map(|draft| {
                    format!(
                        "Carta · Compose · {}",
                        self.config.accounts[draft.account].name
                    )
                })
                .unwrap_or_default(),
            Mode::Views => "Carta · Mailboxes".into(),
            Mode::Attachments => "Carta · Attachments".into(),
            Mode::FileTo => "Carta · Move to folder".into(),
            Mode::Help => "Carta · Keyboard shortcuts".into(),
        };
        let (lines, selected) = match self.mode {
            Mode::Index => (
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
                            "{tagged}{unread} {}  {}",
                            one_line(&row.authors),
                            one_line(&row.subject)
                        )
                    })
                    .collect(),
                Some(self.selected),
            ),
            Mode::FileTo => (
                self.destinations().map(|view| view.title.clone()).collect(),
                Some(self.chooser),
            ),
            Mode::Attachments => (
                self.attachments
                    .iter()
                    .map(|part| format!("{} · {}", part.name, part.kind))
                    .collect(),
                Some(self.attachment),
            ),
            Mode::Views => (
                self.mailboxes
                    .iter()
                    .map(|view| view.title.clone())
                    .collect(),
                Some(self.chooser),
            ),
            _ => (self.text_lines(), None),
        };
        let prompt = self.prompt.as_ref().map(|(prompt, text)| {
            let label = match prompt {
                Prompt::Limit => "Limit (Notmuch query)",
                Prompt::SaveRaw => "Save message to path",
                Prompt::SaveAttachment => "Save attachment to path",
                Prompt::ConfirmSend => "Type yes to send",
                Prompt::ConfirmDiscard => "Type discard to close the draft editor",
            };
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
                });
            }
        }
    }
    mailboxes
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
