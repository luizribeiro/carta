use carta_codegen::{Mode, TagBadge, ThreadField};
use iocraft::prelude::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Default)]
pub struct Frame {
    pub revision: u64,
    pub title: String,
    pub lines: Vec<String>,
    pub selected: Option<usize>,
    pub status: String,
    pub help: String,
    pub prompt: Option<String>,
    pub sidebar: Vec<String>,
    pub sidebar_selected: Option<usize>,
    pub scroll: usize,
    pub column_header: Option<String>,
    pub metadata: Vec<String>,
    pub split: Option<SplitPane>,
    pub thread_rows: Option<ThreadRows>,
}

impl Frame {
    fn line_count(&self) -> usize {
        self.thread_rows
            .as_ref()
            .map_or(self.lines.len(), |threads| threads.rows.len())
    }
}

#[derive(Clone)]
pub struct ThreadRows {
    pub mode: Mode,
    pub mailbox_revision: u64,
    pub rows: Vec<ThreadRow>,
}

#[derive(Clone)]
pub struct ThreadRow {
    pub id: String,
    pub columns: Vec<(ThreadField, String)>,
    pub unread: bool,
    pub badges: Vec<&'static TagBadge>,
}

#[derive(Clone)]
pub struct SplitPane {
    pub placement: SplitPlacement,
    pub percent: u16,
    pub title: String,
    pub metadata: Vec<String>,
    pub lines: Vec<String>,
    pub scroll: usize,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum SplitPlacement {
    Right,
    Bottom,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pointer {
    pub revision: u64,
    pub pane: PointerPane,
    pub action: PointerAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerPane {
    Primary,
    Detail,
    Sidebar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspacePane {
    Primary,
    Reader,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PointerAction {
    Scroll(isize),
    Click(usize),
    ThreadClick {
        row: usize,
        id: String,
        mode: Mode,
        mailbox_revision: u64,
    },
}

pub enum Input {
    Key(iocraft::KeyEvent),
    Resize(u16, u16),
    #[cfg(test)]
    PaneResize(PointerPane, u16, u16),
    Tick,
    Pointer(Pointer),
}

pub enum Update {
    Keep,
    Continue(Frame),
    Exit,
    Suspend,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    Exit,
    Suspend,
}

struct Session {
    update: Box<dyn FnMut(Input) -> Update + Send>,
    exit: Option<ExitReason>,
}

impl Session {
    fn apply(&mut self, update: Update, display: &mut Display) {
        if self.exit.is_some() {
            return;
        }
        match update {
            Update::Keep => {}
            Update::Continue(frame) => display.frame = Some(frame),
            Update::Exit => {
                self.exit = Some(ExitReason::Exit);
                display.frame = None;
            }
            Update::Suspend => {
                self.exit = Some(ExitReason::Suspend);
                display.frame = None;
            }
        }
    }
}

#[derive(Default, Props)]
struct TerminalProps {
    initial: Frame,
    interval: Option<Duration>,
    session: Option<Arc<Mutex<Session>>>,
    updates: Option<smol::channel::Receiver<Update>>,
}

struct Display {
    size: (u16, u16),
    frame: Option<Frame>,
}

fn receive(mut display: State<Display>, session: &mut Session, update: Update, size: (u16, u16)) {
    if session.exit.is_some() {
        return;
    }
    let resized = display.read().size != size;
    if resized || !matches!(update, Update::Keep) {
        let mut display = display.write();
        display.size = size;
        session.apply(update, &mut display);
    }
}

fn dispatch(display: State<Display>, session: &Mutex<Session>, input: Input) {
    let mut size = display.read().size;
    if let Input::Resize(width, height) = input {
        if size == (width, height) || width == 0 || height == 0 {
            return;
        }
        size = (width, height);
    }
    let mut session = session.lock().unwrap();
    if session.exit.is_none() {
        let update = (session.update)(input);
        receive(display, &mut session, update, size);
    }
}

#[component]
fn Terminal(props: &TerminalProps, mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let session = props.session.as_ref().expect("terminal session").clone();
    let display = hooks.use_state(|| {
        let size = crossterm::terminal::size().unwrap_or_default();
        let mut display = Display {
            size,
            frame: Some(props.initial.clone()),
        };
        if size.0 != 0 && size.1 != 0 {
            let mut session = session.lock().unwrap();
            let update = (session.update)(Input::Resize(size.0, size.1));
            session.apply(update, &mut display);
        }
        display
    });
    let event_session = session.clone();
    hooks.use_terminal_events(move |event| {
        let input = match event {
            TerminalEvent::Key(key) if key.kind != KeyEventKind::Release => Input::Key(key),
            TerminalEvent::Resize(width, height) => Input::Resize(width, height),
            TerminalEvent::FullscreenMouse(event) => {
                let display = display.read();
                let Some(frame) = &display.frame else {
                    return;
                };
                let Some(pointer) = pointer_event(frame, display.size, event) else {
                    return;
                };
                Input::Pointer(pointer)
            }
            _ => return,
        };
        dispatch(display, &event_session, input);
    });
    let pushed_updates = props.updates.clone();
    let update_session = session.clone();
    hooks.use_future(async move {
        let Some(updates) = pushed_updates else {
            return;
        };
        while let Ok(update) = updates.recv().await {
            let mut session = update_session.lock().unwrap();
            let size = display.read().size;
            receive(display, &mut session, update, size);
            if session.exit.is_some() {
                return;
            }
        }
        let mut session = update_session.lock().unwrap();
        let size = display.read().size;
        receive(display, &mut session, Update::Exit, size);
    });
    let resize_session = session.clone();
    hooks.use_future(async move {
        // iocraft's crossterm event stream can miss SIGWINCH in a PTY.
        loop {
            smol::Timer::after(Duration::from_millis(200)).await;
            if let Ok((width, height)) = crossterm::terminal::size() {
                dispatch(display, &resize_session, Input::Resize(width, height));
            }
        }
    });
    let interval = props.interval.filter(|interval| !interval.is_zero());
    hooks.use_future(async move {
        let Some(interval) = interval else {
            return;
        };
        loop {
            smol::Timer::after(interval).await;
            dispatch(display, &session, Input::Tick);
            if display.read().frame.is_none() {
                return;
            }
        }
    });
    let mut system = hooks.use_context_mut::<SystemContext>();

    let display = display.read();
    match display.frame.as_ref() {
        Some(frame) => render_frame(frame, display.size.0, display.size.1),
        None => {
            system.exit();
            element!(View).into()
        }
    }
}

pub fn run_with_updates(
    initial: Frame,
    interval: Option<Duration>,
    updates: smol::channel::Receiver<Update>,
    update: impl FnMut(Input) -> Update + Send + 'static,
) -> anyhow::Result<ExitReason> {
    let session = Arc::new(Mutex::new(Session {
        update: Box::new(update),
        exit: None,
    }));
    let mut terminal = element!(Terminal(
        initial: initial,
        interval: interval,
        session: Some(session.clone()),
        updates: Some(updates),
    ));
    smol::block_on(terminal.fullscreen().enable_mouse_capture().ignore_ctrl_c())?;
    let exit = session.lock().unwrap().exit.unwrap_or(ExitReason::Exit);
    Ok(exit)
}

pub fn body_height(height: u16, has_prompt: bool) -> usize {
    usize::from(height).saturating_sub(3 + usize::from(has_prompt))
}

fn first_visible_line(frame: &Frame, rows: usize) -> usize {
    let count = frame.line_count();
    let start = scroll_start(count, frame.scroll, rows);
    match frame.selected.filter(|index| *index < count) {
        Some(index) if rows > 0 => start.clamp((index + 1).saturating_sub(rows), index),
        _ => start,
    }
}

fn scroll_start(lines: usize, scroll: usize, rows: usize) -> usize {
    scroll.min(lines.saturating_sub(rows))
}

pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_line(line: &str) -> String {
    line.chars()
        .filter(|&ch| !strip_terminal_char(ch))
        .collect()
}

fn strip_terminal_char(ch: char) -> bool {
    (ch.is_control() && ch != '\t') || matches!(ch, '\u{2028}' | '\u{2029}')
}

pub fn clean_body(text: &str) -> Option<String> {
    clean_body_while(text, || true).expect("uncancellable body cleaning")
}

pub fn clean_body_while(
    text: &str,
    mut keep_going: impl FnMut() -> bool,
) -> anyhow::Result<Option<String>> {
    let unsafe_char = |ch: char| ch != '\n' && strip_terminal_char(ch);
    let mut cleaned: Option<String> = None;
    let mut start = 0;
    while start < text.len() {
        anyhow::ensure!(keep_going(), "cancelled");
        let end = text.ceil_char_boundary(start.saturating_add(64 * 1024));
        let chunk = &text[start..end];
        if let Some(cleaned) = &mut cleaned {
            cleaned.extend(chunk.chars().filter(|&ch| !unsafe_char(ch)));
        } else if let Some(offset) = chunk.find(unsafe_char) {
            let mut output = String::with_capacity(text.len());
            output.push_str(&text[..start + offset]);
            output.extend(chunk[offset..].chars().filter(|&ch| !unsafe_char(ch)));
            cleaned = Some(output);
        }
        start = end;
    }
    Ok(cleaned)
}

fn clip_line(line: &str, width: usize) -> String {
    let clean = clean_line(line);
    let mut output = String::new();
    let mut column = 0;
    for grapheme in clean.graphemes(true) {
        if grapheme == "\t" {
            let spaces = (8 - column % 8).min(width - column);
            output.extend(std::iter::repeat_n(' ', spaces));
            column += spaces;
            continue;
        }
        let cells = grapheme.width();
        if cells > width - column {
            break;
        }
        if cells != 0 || column != 0 {
            output.push_str(grapheme);
            column += cells;
        }
    }
    output
}

pub fn fit_cell(text: &str, width: u16) -> String {
    let width = usize::from(width);
    let mut text = clip_line(text, width);
    let occupied: usize = text.graphemes(true).map(UnicodeWidthStr::width).sum();
    text.extend(std::iter::repeat_n(' ', width.saturating_sub(occupied)));
    text
}

pub fn wrap_line(line: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let text = clean_line(line);
    let mut cursor = TextRows::new(&text);
    std::iter::from_fn(|| cursor.next_row(&text, width)).collect()
}

pub struct WrappedText {
    width: u16,
    source: WrapSource,
    rows: Vec<String>,
}

enum WrapSource {
    Body(Option<TextRows>),
    Raw(RawRows),
}

impl WrappedText {
    pub fn new(width: u16) -> Self {
        Self {
            width,
            source: WrapSource::Body(None),
            rows: Vec::new(),
        }
    }

    pub fn raw(width: u16) -> Self {
        Self {
            width,
            source: WrapSource::Raw(RawRows {
                next_line: Some(0),
                current: None,
            }),
            rows: Vec::new(),
        }
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn into_rows(self) -> Vec<String> {
        self.rows
    }

    #[cfg(test)]
    fn through(&mut self, text: &str, needed: usize) -> &[String] {
        self.through_while(text, needed, || true)
    }

    /// Reuse the same text until replacing this cache. Non-raw text must be terminal-safe.
    pub fn through_while(
        &mut self,
        text: &str,
        needed: usize,
        mut keep_going: impl FnMut() -> bool,
    ) -> &[String] {
        let width = usize::from(self.width);
        while self.rows.len() < needed && keep_going() {
            let row = match &mut self.source {
                WrapSource::Body(cursor) => cursor
                    .get_or_insert_with(|| TextRows::new(text))
                    .next_row(text, width),
                WrapSource::Raw(raw) => raw.next_row(text, width),
            };
            let Some(row) = row else { break };
            self.rows.push(row);
        }
        &self.rows[..self.rows.len().min(needed)]
    }
}

struct RawRows {
    next_line: Option<usize>,
    current: Option<(String, TextRows)>,
}

impl RawRows {
    fn next_row(&mut self, text: &str, width: usize) -> Option<String> {
        if let Some((line, cursor)) = &mut self.current
            && let Some(row) = cursor.next_row(line, width)
        {
            if cursor.done {
                self.current = None;
            }
            return Some(row);
        }
        let start = self.next_line.take()?;
        let tail = &text[start..];
        let line = if let Some((line, _)) = tail.split_once('\n') {
            self.next_line = Some(start + line.len() + 1);
            line
        } else {
            tail
        };
        let line = if width == 0 {
            String::new()
        } else {
            clean_line(line)
        };
        let mut cursor = TextRows::new(&line);
        let row = cursor.next_row(&line, width);
        self.current = (!cursor.done).then_some((line, cursor));
        row
    }
}

struct TextRows {
    cursor: GraphemeCursor,
    next_byte: usize,
    done: bool,
}

impl TextRows {
    fn new(text: &str) -> Self {
        Self {
            cursor: GraphemeCursor::new(0, text.len(), true),
            next_byte: 0,
            done: false,
        }
    }

    fn peek_grapheme<'a>(&mut self, text: &'a str) -> Option<&'a str> {
        if self.next_byte == self.cursor.cur_cursor() {
            self.cursor
                .next_boundary(text, 0)
                .expect("full sanitized text")?;
        }
        Some(&text[self.next_byte..self.cursor.cur_cursor()])
    }

    fn next_row(&mut self, text: &str, width: usize) -> Option<String> {
        if self.done {
            return None;
        }
        if width == 0 {
            if let Some(end) = text[self.next_byte..].find('\n') {
                self.next_byte += end + 1;
            } else {
                self.done = true;
            }
            return Some(String::new());
        }
        let mut output = String::new();
        let mut column = 0;
        while let Some(grapheme) = self.peek_grapheme(text) {
            if grapheme == "\n" {
                self.next_byte = self.cursor.cur_cursor();
                return Some(output);
            }
            let grapheme_width = grapheme.width();
            if column == width && grapheme_width != 0 {
                return Some(output);
            }
            let cells = if grapheme == "\t" {
                (8 - column % 8).min(width - column)
            } else {
                grapheme_width
            };
            if cells > width - column && column != 0 {
                return Some(output);
            }
            if cells > width {
                output.push('�');
                column = 1;
            } else if grapheme == "\t" {
                output.extend(std::iter::repeat_n(' ', cells));
                column += cells;
            } else if cells != 0 || column != 0 {
                output.push_str(grapheme);
                column += cells;
            }
            self.next_byte = self.cursor.cur_cursor();
        }
        self.done = true;
        Some(output)
    }
}

pub fn content_width(width: u16, has_sidebar: bool) -> usize {
    let width = usize::from(width);
    let sidebar = sidebar_width(width, has_sidebar);
    width - sidebar - usize::from(sidebar > 0)
}

fn sidebar_width(width: usize, has_sidebar: bool) -> usize {
    if has_sidebar && width >= 3 {
        (width / 4).clamp(1, 30)
    } else {
        0
    }
}

fn pane_sidebar_width(width: u16, workspace_width: u16, has_sidebar: bool) -> usize {
    sidebar_width(usize::from(workspace_width), has_sidebar)
        .min(usize::from(width.saturating_sub(2)))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rect {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Rect {
    fn contains(self, x: usize, y: usize) -> bool {
        (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
    }

    fn below(self, rows: usize) -> Self {
        Self {
            y: self.y + rows,
            height: self.height - rows,
            ..self
        }
    }

    fn size(self) -> (u16, u16) {
        (self.width as u16, self.height as u16)
    }
}

struct DetailLayout {
    top: Rect,
    body: Rect,
}

impl DetailLayout {
    fn new(pane: Rect, split: &SplitPane) -> Self {
        let title_rows = usize::from(!split.title.is_empty() && pane.height > 1);
        let meta_rows = split
            .metadata
            .len()
            .min(pane.height.saturating_sub(title_rows + 1));
        let top = Rect {
            height: title_rows + meta_rows,
            ..pane
        };
        let body = pane.below(top.height);
        Self { top, body }
    }
}

#[derive(Default)]
struct Layout {
    sidebar: Rect,
    primary: Rect,
    header: Option<Rect>,
    metadata: Rect,
    detail: Option<DetailLayout>,
    split_rule: Option<(Rect, SplitPlacement)>,
}

impl Layout {
    fn new(
        width: u16,
        height: u16,
        sidebar_width: usize,
        has_prompt: bool,
        has_header: bool,
        metadata: usize,
        split: Option<&SplitPane>,
    ) -> Self {
        let width = usize::from(width);
        let rows = body_height(height, has_prompt);
        let sidebar = Rect {
            x: 0,
            y: 1,
            width: sidebar_width,
            height: rows,
        };
        let main_x = sidebar_width + usize::from(sidebar_width > 0);
        let mut primary = Rect {
            x: main_x,
            y: 1,
            width: width - main_x,
            height: rows,
        };
        let mut split_rule = None;
        let detail = split.and_then(|split| {
            let percent = usize::from(split.percent.clamp(15, 85));
            let split_at = |total: usize| {
                let available = total - 1;
                let edge = (available / 3).clamp(1, 10);
                (available * percent / 100).clamp(edge, available - edge)
            };
            let pane = match split.placement {
                SplitPlacement::Right if primary.width >= 3 && rows > 0 => {
                    let detail_width = split_at(primary.width);
                    primary.width -= detail_width + 1;
                    let rule = Rect {
                        x: main_x + primary.width,
                        width: 1,
                        ..primary
                    };
                    split_rule = Some((rule, split.placement));
                    Rect {
                        x: rule.x + 1,
                        width: detail_width,
                        ..primary
                    }
                }
                SplitPlacement::Bottom if rows >= 3 && primary.width > 0 => {
                    let detail_height = split_at(primary.height);
                    primary.height -= detail_height + 1;
                    let rule = Rect {
                        y: primary.y + primary.height,
                        height: 1,
                        ..primary
                    };
                    split_rule = Some((rule, split.placement));
                    Rect {
                        y: rule.y + 1,
                        height: detail_height,
                        ..primary
                    }
                }
                _ => return None,
            };
            Some(DetailLayout::new(pane, split))
        });
        let header = (has_header && primary.height > 1).then_some(Rect {
            height: 1,
            ..primary
        });
        if header.is_some() {
            primary = primary.below(1);
        }

        let metadata = Rect {
            height: metadata.min(primary.height.saturating_sub(1)),
            ..primary
        };
        primary = primary.below(metadata.height);
        Self {
            sidebar,
            primary,
            header,
            metadata,
            detail,
            split_rule,
        }
    }

    fn frame(width: u16, height: u16, frame: &Frame) -> Self {
        Self::new(
            width,
            height,
            sidebar_width(usize::from(width), !frame.sidebar.is_empty()),
            frame.prompt.is_some(),
            frame.column_header.is_some(),
            frame.metadata.len(),
            frame.split.as_ref(),
        )
    }

    fn primary_pane((width, height): (u16, u16), workspace_width: u16, frame: &Frame) -> Self {
        Self::new(
            width,
            height,
            pane_sidebar_width(width, workspace_width, !frame.sidebar.is_empty()),
            frame.prompt.is_some(),
            frame.column_header.is_some(),
            frame.metadata.len(),
            None,
        )
    }

    fn reader_pane(
        (width, height): (u16, u16),
        workspace_width: u16,
        has_sidebar: bool,
        has_prompt: bool,
        split: &SplitPane,
    ) -> DetailLayout {
        let sidebar = pane_sidebar_width(
            width,
            workspace_width,
            has_sidebar && split.placement == SplitPlacement::Bottom,
        );
        let x = sidebar + usize::from(sidebar > 0);
        let height = usize::from(height).saturating_sub(2 + usize::from(has_prompt));
        DetailLayout::new(
            Rect {
                x,
                y: 0,
                width: usize::from(width) - x,
                height,
            },
            split,
        )
    }

    fn pane(pane: WorkspacePane, size: (u16, u16), workspace_width: u16, frame: &Frame) -> Self {
        match pane {
            WorkspacePane::Primary => Self::primary_pane(size, workspace_width, frame),
            WorkspacePane::Reader => Self {
                detail: frame.split.as_ref().map(|split| {
                    Self::reader_pane(
                        size,
                        workspace_width,
                        !frame.sidebar.is_empty(),
                        frame.prompt.is_some(),
                        split,
                    )
                }),
                ..Self::default()
            },
        }
    }
}

pub fn primary_body_size(width: u16, height: u16, frame: &Frame) -> (u16, u16) {
    if frame.split.is_none() {
        return primary_pane_body_size((width, height), width, frame);
    }
    Layout::frame(width, height, frame).primary.size()
}

pub fn primary_pane_body_size(size: (u16, u16), workspace_width: u16, frame: &Frame) -> (u16, u16) {
    Layout::primary_pane(size, workspace_width, frame)
        .primary
        .size()
}

pub fn reader_pane_body_size(
    size: (u16, u16),
    workspace_width: u16,
    has_sidebar: bool,
    has_prompt: bool,
    split: &SplitPane,
) -> (u16, u16) {
    Layout::reader_pane(size, workspace_width, has_sidebar, has_prompt, split)
        .body
        .size()
}

pub fn split_body_size(
    width: u16,
    height: u16,
    has_sidebar: bool,
    has_prompt: bool,
    has_header: bool,
    split: &SplitPane,
) -> (u16, u16) {
    Layout::new(
        width,
        height,
        sidebar_width(usize::from(width), has_sidebar),
        has_prompt,
        has_header,
        0,
        Some(split),
    )
    .detail
    .map_or((0, 0), |detail| detail.body.size())
}

fn pointer_event(frame: &Frame, size: (u16, u16), event: FullscreenMouseEvent) -> Option<Pointer> {
    pointer_in_layout(frame, Layout::frame(size.0, size.1, frame), event)
}

pub fn pane_pointer_event(
    frame: &Frame,
    pane: WorkspacePane,
    size: (u16, u16),
    workspace_width: u16,
    event: FullscreenMouseEvent,
) -> Option<Pointer> {
    pointer_in_layout(
        frame,
        Layout::pane(pane, size, workspace_width, frame),
        event,
    )
}

fn pointer_in_layout(
    frame: &Frame,
    layout: Layout,
    event: FullscreenMouseEvent,
) -> Option<Pointer> {
    let wheel = match event.kind {
        MouseEventKind::Down(MouseButton::Left) => None,
        MouseEventKind::ScrollUp => Some(-1),
        MouseEventKind::ScrollDown => Some(1),
        _ => return None,
    };
    let x = usize::from(event.column);
    let y = usize::from(event.row);
    let pane = |pane, row: Option<usize>| {
        let action = if let Some(amount) = wheel {
            PointerAction::Scroll(amount)
        } else {
            let row = row?;
            match (pane, &frame.thread_rows) {
                (PointerPane::Primary, Some(threads)) => PointerAction::ThreadClick {
                    row: y - layout.primary.y,
                    id: threads.rows.get(row)?.id.clone(),
                    mode: threads.mode,
                    mailbox_revision: threads.mailbox_revision,
                },
                _ => PointerAction::Click(row),
            }
        };
        Some(Pointer {
            revision: frame.revision,
            pane,
            action,
        })
    };
    if layout.sidebar.contains(x, y) {
        let row = y - layout.sidebar.y;
        return pane(
            PointerPane::Sidebar,
            (row < frame.sidebar.len()).then_some(row),
        );
    }
    if layout.primary.contains(x, y) {
        let row = first_visible_line(frame, layout.primary.height) + y - layout.primary.y;
        return pane(
            PointerPane::Primary,
            (row < frame.line_count()).then_some(row),
        );
    }
    if wheel.is_some()
        && (layout.metadata.contains(x, y) || layout.header.is_some_and(|rect| rect.contains(x, y)))
    {
        return pane(PointerPane::Primary, None);
    }
    if let Some((detail, split)) = layout.detail.zip(frame.split.as_ref()) {
        if detail.body.contains(x, y) {
            let start = scroll_start(split.lines.len(), split.scroll, detail.body.height);
            let row = start + y - detail.body.y;
            return pane(
                PointerPane::Detail,
                (row < split.lines.len()).then_some(row),
            );
        }
        if wheel.is_some() && detail.top.contains(x, y) {
            return pane(PointerPane::Detail, None);
        }
    }
    None
}

fn region(rect: Rect, content: Vec<AnyElement<'static>>) -> AnyElement<'static> {
    element! {
        View(
            position: Position::Absolute,
            left: rect.x as u32,
            top: rect.y as u32,
            width: rect.width as u32,
            height: rect.height as u32,
            flex_direction: FlexDirection::Column,
        ) {
            #(content)
        }
    }
    .into()
}

#[derive(Clone, Copy)]
struct Ink {
    foreground: Option<Color>,
    background: Option<Color>,
    weight: Weight,
}

// Indexed colors from the NeoMutt Monokai palette.
const BACKGROUND: Color = Color::AnsiValue(234);
const GRAY: Color = Color::AnsiValue(245);
const DARK_GRAY: Color = Color::AnsiValue(235);
const CURSOR: Color = Color::AnsiValue(238);
const BODY: Ink = Ink {
    foreground: Some(Color::Grey),
    background: None,
    weight: Weight::Normal,
};
const SECONDARY: Ink = Ink {
    foreground: Some(GRAY),
    ..BODY
};
const STATUS: Ink = Ink {
    background: Some(DARK_GRAY),
    ..SECONDARY
};
const SELECTED: Ink = Ink {
    foreground: Some(Color::White),
    background: Some(CURSOR),
    ..BODY
};
const HEADING: Ink = Ink {
    foreground: Some(Color::White),
    weight: Weight::Bold,
    ..BODY
};

fn line(text: &str, width: usize, ink: Ink) -> AnyElement<'static> {
    element! {
        View(height: 1, flex_shrink: 0.0, background_color: ink.background) {
            Text(
                content: clip_line(text, width),
                color: ink.foreground,
                weight: ink.weight,
                wrap: TextWrap::NoWrap,
            )
        }
    }
    .into()
}

fn thread_line(row: &ThreadRow, width: usize, selected: bool) -> AnyElement<'static> {
    let triaged = !row.badges.is_empty();
    let triaged_weight =
        if triaged && std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty()) {
            Weight::Light
        } else {
            Weight::Normal
        };
    let mut remaining = width;
    let mut contents = Vec::new();
    let mut push = |text: &str, color, weight| {
        if remaining == 0 {
            return;
        }
        let clipped = clip_line(text, remaining);
        remaining = if clipped == clean_line(text) {
            remaining
                - clipped
                    .graphemes(true)
                    .map(UnicodeWidthStr::width)
                    .sum::<usize>()
        } else {
            0
        };
        contents.push(MixedTextContent::new(clipped).color(color).weight(weight));
    };
    for (index, (field, text)) in row.columns.iter().enumerate() {
        let (color, weight) = if triaged {
            (GRAY, triaged_weight)
        } else if selected {
            (Color::White, Weight::Normal)
        } else {
            match field {
                ThreadField::Age => (Color::AnsiValue(198), Weight::Normal),
                ThreadField::Authors if row.unread => (Color::AnsiValue(112), Weight::Bold),
                ThreadField::Authors => (Color::AnsiValue(112), Weight::Normal),
                ThreadField::Subject if row.unread => (Color::White, Weight::Normal),
                ThreadField::Subject => (Color::Grey, Weight::Normal),
                _ => (GRAY, Weight::Normal),
            }
        };
        if index > 0 {
            push(" ", color, weight);
        }
        push(text, color, weight);
    }
    for (index, badge) in row.badges.iter().enumerate() {
        let prefix = if index == 0 { "  [" } else { ", " };
        let suffix = if index + 1 == row.badges.len() {
            "]"
        } else {
            ""
        };
        let color = match badge.tag {
            "spam-review" => Color::AnsiValue(160),
            "to-archive" => Color::AnsiValue(81),
            "to-trash" => Color::AnsiValue(141),
            _ => GRAY,
        };
        push(
            &format!("{prefix}{}{suffix}", badge.label),
            color,
            Weight::Normal,
        );
    }

    element! {
        View(height: 1, flex_shrink: 0.0, background_color: selected.then_some(CURSOR)) {
            MixedText(contents: contents, wrap: TextWrap::NoWrap)
        }
    }
    .into()
}

fn rule(rect: Rect, direction: SplitPlacement) -> AnyElement<'static> {
    let bar = match direction {
        SplitPlacement::Right => "│".to_owned(),
        SplitPlacement::Bottom => "─".repeat(rect.width),
    };
    let ink = Ink {
        foreground: Some(DARK_GRAY),
        ..BODY
    };
    region(
        rect,
        (0..rect.height)
            .map(|_| line(&bar, rect.width, ink))
            .collect(),
    )
}

fn chrome_regions(
    regions: &mut Vec<AnyElement<'static>>,
    frame: &Frame,
    (width, height): (u16, u16),
    title: Option<&str>,
) {
    let (width, height) = (usize::from(width), usize::from(height));
    let show_prompt = frame.prompt.is_some() && height > 0;
    let top_rows = height - usize::from(show_prompt);
    let mut bar = |y, text, ink| {
        let area = Rect {
            x: 0,
            y,
            width,
            height: 1,
        };
        regions.push(region(area, vec![line(text, width, ink)]));
    };
    if let Some(title) = title.filter(|_| top_rows > 0) {
        bar(0, title, STATUS);
    }
    if top_rows > 1 {
        bar(top_rows.saturating_sub(2).max(1), &frame.status, STATUS);
    }
    if top_rows > 2 {
        bar(top_rows - 1, &frame.help, STATUS);
    }
    if let Some(prompt) = frame.prompt.as_ref().filter(|_| show_prompt) {
        bar(height - 1, prompt, HEADING);
    }
}

fn primary_regions(regions: &mut Vec<AnyElement<'static>>, frame: &Frame, layout: &Layout) {
    if layout.sidebar.width > 0 {
        regions.push(region(
            layout.sidebar,
            frame
                .sidebar
                .iter()
                .enumerate()
                .take(layout.sidebar.height)
                .map(|(index, text)| {
                    let ink = if frame.sidebar_selected == Some(index) {
                        SELECTED
                    } else {
                        SECONDARY
                    };
                    line(text, layout.sidebar.width, ink)
                })
                .collect(),
        ));
        regions.push(rule(
            Rect {
                x: layout.sidebar.width,
                width: 1,
                ..layout.sidebar
            },
            SplitPlacement::Right,
        ));
    }
    if let Some(header) = layout.header.zip(frame.column_header.as_ref()) {
        regions.push(region(
            header.0,
            vec![line(header.1, header.0.width, SECONDARY)],
        ));
    }

    if layout.metadata.height > 0 {
        regions.push(region(
            layout.metadata,
            frame
                .metadata
                .iter()
                .take(layout.metadata.height)
                .map(|text| line(text, layout.metadata.width, SECONDARY))
                .collect(),
        ));
    }

    let primary = layout.primary;
    let start = first_visible_line(frame, primary.height);
    let primary_lines = if let Some(threads) = &frame.thread_rows {
        threads
            .rows
            .iter()
            .enumerate()
            .skip(start)
            .take(primary.height)
            .map(|(index, row)| thread_line(row, primary.width, frame.selected == Some(index)))
            .collect()
    } else {
        frame
            .lines
            .iter()
            .enumerate()
            .skip(start)
            .take(primary.height)
            .map(|(index, text)| {
                let ink = if frame.selected == Some(index) {
                    SELECTED
                } else {
                    BODY
                };
                line(text, primary.width, ink)
            })
            .collect()
    };
    regions.push(region(primary, primary_lines));
}

fn detail_regions(regions: &mut Vec<AnyElement<'static>>, frame: &Frame, layout: &Layout) {
    if let Some((detail, split)) = layout.detail.as_ref().zip(frame.split.as_ref()) {
        let mut top = Vec::new();
        if detail.top.height > 0 && !split.title.is_empty() {
            top.push(line(&split.title, detail.top.width, HEADING));
        }
        top.extend(
            split
                .metadata
                .iter()
                .take(detail.top.height - top.len())
                .map(|text| line(text, detail.top.width, SECONDARY)),
        );
        regions.push(region(detail.top, top));
        let start = scroll_start(split.lines.len(), split.scroll, detail.body.height);
        regions.push(region(
            detail.body,
            split
                .lines
                .iter()
                .skip(start)
                .take(detail.body.height)
                .map(|text| line(text, detail.body.width, BODY))
                .collect(),
        ));
    }
}

fn render_frame(frame: &Frame, width: u16, height: u16) -> AnyElement<'static> {
    let layout = Layout::frame(width, height, frame);
    let mut regions = Vec::new();
    chrome_regions(&mut regions, frame, (width, height), Some(&frame.title));
    primary_regions(&mut regions, frame, &layout);
    if let Some((rect, direction)) = layout.split_rule {
        regions.push(rule(rect, direction));
    }
    detail_regions(&mut regions, frame, &layout);

    element! {
        View(width: width as u32, height: height as u32, background_color: BACKGROUND) {
            #(regions)
        }
    }
    .into()
}

pub fn render_pane(
    frame: &Frame,
    pane: WorkspacePane,
    size: (u16, u16),
    workspace_width: u16,
) -> AnyElement<'static> {
    let layout = Layout::pane(pane, size, workspace_width, frame);
    let mut regions = Vec::new();
    let title = (pane == WorkspacePane::Primary).then_some(frame.title.as_str());
    chrome_regions(&mut regions, frame, size, title);
    match pane {
        WorkspacePane::Primary => primary_regions(&mut regions, frame, &layout),
        WorkspacePane::Reader => detail_regions(&mut regions, frame, &layout),
    }
    let (width, height) = size;
    element! {
        View(width: width, height: height, background_color: BACKGROUND) {
            #(regions)
        }
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_display_cells_and_removes_line_controls() {
        assert_eq!(clip_line("Re: 日\u{1b}\n本語", 7), "Re: 日");
        assert_eq!(clip_line("De\u{301}jà\tVu", 10), "De\u{301}jà    Vu");
        assert_eq!(clip_line("📩abc", 1), "");
        assert_eq!(clip_line("Hi\u{2028}there", 8), "Hithere");
    }

    #[test]
    fn triaged_thread_uses_muted_text_even_when_selected() {
        static ARCHIVE: TagBadge = TagBadge {
            tag: "to-archive",
            label: "archive",
        };
        let mut row = ThreadRow {
            id: "thread:fixture".into(),
            columns: vec![(ThreadField::Subject, "Fixture subject".into())],
            unread: true,
            badges: Vec::new(),
        };
        let render = |row: &ThreadRow, selected| thread_line(row, 40, selected).render(Some(40));
        let unread = render(&row, false);
        assert_eq!(
            unread.cell(0, 0).unwrap().text_style().unwrap().color,
            Some(Color::White)
        );
        row.badges.push(&ARCHIVE);
        for selected in [false, true] {
            let canvas = render(&row, selected);
            let subject = canvas.cell(0, 0).unwrap();
            let badge = canvas.cell(17, 0).unwrap();
            assert_eq!(subject.text_style().unwrap().color, Some(GRAY));
            assert_eq!(subject.background_color, selected.then_some(CURSOR));
            assert_eq!(badge.text(), Some("["));
            assert_eq!(
                badge.text_style().unwrap().color,
                Some(Color::AnsiValue(81))
            );
        }
    }

    #[test]
    fn wraps_message_lines_at_display_width() {
        assert_eq!(wrap_line("Re: 日本語", 6), ["Re: 日", "本語"]);
        assert_eq!(wrap_line("a\tb", 8), ["a       ", "b"]);
        assert_eq!(wrap_line("", 42), [""]);
        assert_eq!(wrap_line("日a", 1), ["�", "a"]);
    }

    #[test]
    fn wraps_only_requested_rows_of_a_long_logical_line() {
        let long = "日🇨🇦👩‍💻a\tCafe\u{301}\u{1b}".repeat(4096);
        let text = format!("{long}\n\nLast\t行\n");
        let clean = clean_body(&text).unwrap();
        let mut cache = WrappedText::new(11);
        assert_eq!(cache.width(), 11);
        assert!(cache.through(&clean, 0).is_empty());
        assert!(matches!(cache.source, WrapSource::Body(None)));

        assert_eq!(cache.through(&clean, 2).len(), 2);
        assert_eq!(cache.rows.len(), 2);
        let WrapSource::Body(Some(cursor)) = &cache.source else {
            panic!("body cursor")
        };
        assert!(cursor.next_byte < 128);
        assert!(cursor.cursor.cur_cursor() < 128);

        let expected: Vec<_> = text
            .split('\n')
            .flat_map(|line| wrap_line(line, 11))
            .collect();
        assert_eq!(cache.through(&clean, 2), &expected[..2]);
        assert_eq!(cache.through(&clean, 217), &expected[..217]);
        assert_eq!(cache.through(&clean, 3), &expected[..3]);
        assert_eq!(cache.rows.len(), 217);
        assert_eq!(cache.through(&clean, usize::MAX), expected);
        assert!(matches!(
            cache.source,
            WrapSource::Body(Some(TextRows { done: true, .. }))
        ));
    }

    #[test]
    fn incremental_wrap_preserves_empty_and_trailing_logical_lines() {
        assert_eq!(WrappedText::new(5).through("", 4), [""]);
        assert_eq!(WrappedText::new(5).through("\n\n", 5), ["", "", ""]);
        assert_eq!(WrappedText::new(0).through("abc\n\n", 5), ["", "", ""]);
        assert_eq!(
            WrappedText::new(1).through("日e\u{301}\tX\n", 10),
            ["�", "e\u{301}", " ", "X", ""]
        );
        assert_eq!(WrappedText::new(2).through("ab\ncd", 5), ["ab", "cd"]);
        assert_eq!(clean_body("ab\t\n日"), None);
        assert_eq!(
            clean_body("a\u{1b}\r\nb\u{2028}\t").as_deref(),
            Some("a\nb\t")
        );
        let input = "ab\r\ne\u{301}\u{1b}f\r\n";
        let clean = clean_body(input).unwrap();
        let expected = ["ab", "e\u{301}f", ""];
        assert_eq!(WrappedText::new(2).through(&clean, 10), expected);
        assert_eq!(WrappedText::raw(2).through(input, 10), expected);
    }

    #[test]
    fn body_cleaning_can_stop_between_utf8_chunks() -> anyhow::Result<()> {
        let prefix = format!("{}日", "a".repeat(64 * 1024 - 1));
        let text = format!("{prefix}\u{1b}\r\nrest");
        assert_eq!(
            clean_body_while(&text, || true)?,
            Some(format!("{prefix}\nrest"))
        );

        let mut first = true;
        let error = clean_body_while(&text, || std::mem::take(&mut first)).unwrap_err();
        assert_eq!(error.to_string(), "cancelled");
        Ok(())
    }

    #[test]
    fn wrapping_can_stop_between_rows_and_resume() {
        for mut text in [WrappedText::new(4), WrappedText::raw(4)] {
            let content = "abcdefghijk\n\nlast line";
            let mut budget = 2;
            let partial = text.through_while(content, usize::MAX, || {
                if budget == 0 {
                    return false;
                }
                budget -= 1;
                true
            });
            assert_eq!(partial, ["abcd", "efgh"]);
            assert_eq!(
                text.through(content, usize::MAX),
                ["abcd", "efgh", "ijk", "", "last", " lin", "e"]
            );
        }
    }

    #[test]
    fn scrolls_window_to_selected_row_and_caps_pager_offset() {
        let mut frame = Frame {
            lines: (0..27).map(|number| number.to_string()).collect(),
            selected: Some(13),
            ..Frame::default()
        };
        assert_eq!(first_visible_line(&frame, 4), 10);
        frame.scroll = 24;
        assert_eq!(first_visible_line(&frame, 4), 13);
        frame.selected = None;
        assert_eq!(first_visible_line(&frame, 4), 23);
    }
    fn split_fixture(placement: SplitPlacement) -> Frame {
        Frame {
            title: "Carta · Inbox".into(),
            column_header: Some("Date  Subject".into()),
            lines: (0..30).map(|row| format!("Thread {row:02}")).collect(),
            selected: Some(12),
            sidebar: vec!["Inbox".into(), "Sent".into()],
            split: Some(SplitPane {
                placement,
                percent: 50,
                title: "Message preview".into(),
                metadata: vec!["From: test@example.test".into(), "Subject: Fixture".into()],
                lines: (0..40).map(|row| format!("Body line {row:02}")).collect(),
                scroll: 4,
            }),
            ..Frame::default()
        }
    }

    #[test]
    fn pane_sidebar_leaves_space_for_content_in_small_viewports() {
        let frame = split_fixture(SplitPlacement::Bottom);
        let split = frame.split.as_ref().unwrap();
        assert_eq!(primary_pane_body_size((2, 5), 160, &frame), (2, 1));
        assert_eq!(primary_pane_body_size((3, 5), 160, &frame), (1, 1));
        assert_eq!(
            reader_pane_body_size((3, 4), 160, true, false, split),
            (1, 1)
        );
        assert_eq!(
            reader_pane_body_size((3, 4), 160, true, true, split),
            (1, 1)
        );
    }

    #[test]
    fn primary_pane_keeps_workspace_sidebar_width() {
        let frame = split_fixture(SplitPlacement::Right);
        let size = (70, 10);
        assert_eq!(primary_pane_body_size(size, 180, &frame), (39, 6));
        let hit = |column| {
            pane_pointer_event(
                &frame,
                WorkspacePane::Primary,
                size,
                180,
                FullscreenMouseEvent::new(MouseEventKind::ScrollDown, column, 2),
            )
            .map(|pointer| pointer.pane)
        };
        assert_eq!(hit(29), Some(PointerPane::Sidebar));
        assert_eq!(hit(30), None);
        assert_eq!(hit(31), Some(PointerPane::Primary));
        let rendered = render_pane(&frame, WorkspacePane::Primary, size, 180).to_string();
        assert!(rendered.contains("Date  Subject"));
        assert!(rendered.contains("Thread 12"));
        assert!(!rendered.contains("Message preview"));
    }

    #[test]
    fn reader_pane_uses_local_mouse_coordinates_and_reserves_prompt() {
        let mut frame = split_fixture(SplitPlacement::Bottom);
        frame.prompt = Some("Search: fixture".into());
        let size = (100, 10);
        let split = frame.split.as_ref().unwrap();
        assert_eq!(reader_pane_body_size(size, 100, true, true, split), (74, 4));
        let hit = |column, row| {
            pane_pointer_event(
                &frame,
                WorkspacePane::Reader,
                size,
                100,
                FullscreenMouseEvent::new(MouseEventKind::ScrollDown, column, row),
            )
            .map(|pointer| pointer.pane)
        };
        assert_eq!(hit(25, 3), None);
        assert_eq!(hit(26, 1), Some(PointerPane::Detail));
        assert_eq!(hit(26, 3), Some(PointerPane::Detail));
        assert_eq!(hit(26, 9), None);
        let rendered = render_pane(&frame, WorkspacePane::Reader, size, 100).to_string();
        let rows = rendered.lines().collect::<Vec<_>>();
        assert!(rows[3].contains("Body line 04"));
        assert!(rows[9].contains("Search: fixture"));
    }

    #[test]
    fn right_split_aligns_headers_metadata_and_pointer_rows() {
        let mut frame = split_fixture(SplitPlacement::Right);
        frame.revision = 7;
        let size = (80, 12);
        assert_eq!(primary_body_size(size.0, size.1, &frame), (29, 8));
        assert_eq!(
            split_body_size(
                size.0,
                size.1,
                true,
                false,
                true,
                frame.split.as_ref().unwrap()
            ),
            (29, 6)
        );

        let hit = |pane, kind, col, row| {
            let pane_size = match pane {
                WorkspacePane::Primary => (50, 12),
                WorkspacePane::Reader => (29, 12),
            };
            pane_pointer_event(
                &frame,
                pane,
                pane_size,
                size.0,
                FullscreenMouseEvent::new(kind, col, row),
            )
        };
        let left = MouseEventKind::Down(MouseButton::Left);
        let primary = WorkspacePane::Primary;
        let reader = WorkspacePane::Reader;
        assert_eq!(
            hit(primary, left, 21, 2),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Primary,
                action: PointerAction::Click(5)
            })
        );
        assert_eq!(
            hit(reader, left, 0, 3),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Detail,
                action: PointerAction::Click(4)
            })
        );
        assert_eq!(
            hit(primary, left, 0, 2),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Sidebar,
                action: PointerAction::Click(1)
            })
        );
        assert_eq!(hit(primary, left, 0, 3), None);
        assert_eq!(hit(primary, left, 20, 2), None);
        assert_eq!(hit(reader, left, 0, 2), None);
        assert_eq!(
            hit(reader, MouseEventKind::ScrollDown, 0, 2),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Detail,
                action: PointerAction::Scroll(1)
            })
        );
        let rendered = render_pane(&frame, reader, (29, 12), 80).to_string();
        let rows: Vec<_> = rendered.lines().collect();
        assert!(rows[0].contains("Message preview"));
        assert!(rows[1].contains("From: test@example.test"));
        assert!(rows[3].contains("Body line 04"));
        assert!(!rendered.contains("Body line 03"));
    }

    #[test]
    fn primary_thread_click_uses_the_rendered_row_id() {
        let mut frame = split_fixture(SplitPlacement::Right);
        frame.revision = 7;
        frame.selected = Some(5);
        frame.thread_rows = Some(ThreadRows {
            mode: Mode::Pager,
            mailbox_revision: 3,
            rows: (0..30)
                .map(|row| ThreadRow {
                    id: format!("thread-id-{row}"),
                    columns: Vec::new(),
                    unread: false,
                    badges: Vec::new(),
                })
                .collect(),
        });
        frame.scroll = 5;
        let size = (80, 12);
        let body = Layout::primary_pane(size, size.0, &frame).primary;
        let hit = |kind, row| {
            pane_pointer_event(
                &frame,
                WorkspacePane::Primary,
                size,
                size.0,
                FullscreenMouseEvent::new(kind, body.x as u16, (body.y + row) as u16),
            )
        };
        let left = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(
            hit(left, 0),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Primary,
                action: PointerAction::ThreadClick {
                    row: 0,
                    id: "thread-id-5".into(),
                    mode: Mode::Pager,
                    mailbox_revision: 3,
                },
            })
        );
        assert_eq!(hit(left, body.height), None);
        assert_eq!(
            hit(MouseEventKind::ScrollDown, 1),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Primary,
                action: PointerAction::Scroll(1),
            })
        );
    }

    #[test]
    fn bottom_split_reserves_body_space_and_hides_when_it_cannot_fit() {
        let mut frame = split_fixture(SplitPlacement::Bottom);
        frame.prompt = Some("Search".into());
        let layout = Layout::frame(40, 15, &frame);
        assert_eq!(layout.primary.size(), (29, 4));
        assert_eq!(
            layout.detail.unwrap().body,
            Rect {
                x: 11,
                y: 10,
                width: 29,
                height: 2
            }
        );
        let small = Layout::frame(2, 6, &frame);
        assert!(small.detail.is_none());
        assert!(small.split_rule.is_none());
        assert_eq!(small.primary.size(), (2, 1));
    }
    #[test]
    fn primary_metadata_remains_visible_while_body_scrolls() {
        let mut frame = split_fixture(SplitPlacement::Right);
        frame.split = None;
        frame.column_header = None;
        frame.metadata = vec!["From: sender".into(), "To: mailbox".into()];
        frame.selected = None;
        frame.scroll = 5;
        assert_eq!(primary_body_size(70, 10, &frame), (52, 5));
        let size = (70, 10);
        let layout = Layout::primary_pane(size, 70, &frame);
        let rendered = render_pane(&frame, WorkspacePane::Primary, size, 70).to_string();
        let rows = rendered.lines().collect::<Vec<_>>();
        assert!(rows[1].contains("From: sender"));
        assert!(rows[2].contains("To: mailbox"));
        assert!(rows[3].contains("Thread 05"));
        assert_eq!(
            pane_pointer_event(
                &frame,
                WorkspacePane::Primary,
                size,
                70,
                FullscreenMouseEvent::new(
                    MouseEventKind::Down(MouseButton::Left),
                    layout.primary.x as u16,
                    layout.primary.y as u16,
                ),
            ),
            Some(Pointer {
                revision: 0,
                pane: PointerPane::Primary,
                action: PointerAction::Click(5)
            })
        );
        assert_eq!(fit_cell("日a!", 3), "日a");
        assert_eq!(fit_cell("日a", 5), "日a  ");
    }
}
