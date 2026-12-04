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
    pub scroll: usize,
    pub column_header: Option<String>,
    pub metadata: Vec<String>,
    pub split: Option<SplitPane>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitPlacement {
    Right,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
pub enum PointerAction {
    Scroll(isize),
    Click(usize),
}

pub enum Input {
    Key(iocraft::KeyEvent),
    Resize(u16, u16),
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
    let start = scroll_start(frame.lines.len(), frame.scroll, rows);
    match frame.selected.filter(|index| *index < frame.lines.len()) {
        Some(index) if rows > 0 => start.clamp((index + 1).saturating_sub(rows), index),
        _ => start,
    }
}

fn scroll_start(lines: usize, scroll: usize, rows: usize) -> usize {
    scroll.min(lines.saturating_sub(rows))
}

fn clean_line(line: &str) -> String {
    line.chars()
        .filter(|ch| !ch.is_control() || *ch == '\t')
        .filter(|ch| !matches!(ch, '\u{2028}' | '\u{2029}'))
        .collect()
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
    let mut line = LogicalLine::new(line, width);
    std::iter::from_fn(|| line.next_row(width)).collect()
}

pub struct WrappedText {
    width: u16,
    next_line: Option<usize>,
    line: Option<LogicalLine>,
    rows: Vec<String>,
}

impl WrappedText {
    pub fn new(width: u16) -> Self {
        Self {
            width,
            next_line: Some(0),
            line: None,
            rows: Vec::new(),
        }
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    /// Returns up to `needed` visual rows. Reuse the same text until replacing this cache.
    pub fn through(&mut self, text: &str, needed: usize) -> &[String] {
        let width = usize::from(self.width);
        while self.rows.len() < needed {
            if let Some(line) = &mut self.line
                && let Some(row) = line.next_row(width)
            {
                self.rows.push(row);
                if line.done {
                    self.line = None;
                }
                continue;
            }

            let Some(start) = self.next_line.take() else {
                break;
            };
            let tail = &text[start..];
            let line = if let Some(end) = tail.find('\n') {
                self.next_line = Some(start + end + 1);
                &tail[..end]
            } else {
                tail
            };
            self.line = Some(LogicalLine::new(line, width));
        }
        &self.rows[..self.rows.len().min(needed)]
    }
}

struct LogicalLine {
    clean: String,
    cursor: GraphemeCursor,
    next_byte: usize,
    done: bool,
}

impl LogicalLine {
    fn new(line: &str, width: usize) -> Self {
        let clean = if width == 0 {
            String::new()
        } else {
            clean_line(line)
        };
        Self {
            cursor: GraphemeCursor::new(0, clean.len(), true),
            clean,
            next_byte: 0,
            done: false,
        }
    }

    fn peek_grapheme(&mut self) -> Option<&str> {
        if self.next_byte == self.cursor.cur_cursor() {
            self.cursor
                .next_boundary(&self.clean, 0)
                .expect("full sanitized logical line")?;
        }
        Some(&self.clean[self.next_byte..self.cursor.cur_cursor()])
    }

    fn next_row(&mut self, width: usize) -> Option<String> {
        if self.done {
            return None;
        }
        let mut output = String::new();
        let mut column = 0;
        while let Some(grapheme) = self.peek_grapheme() {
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
        has_sidebar: bool,
        has_prompt: bool,
        has_header: bool,
        metadata: usize,
        split: Option<&SplitPane>,
    ) -> Self {
        let width = usize::from(width);
        let rows = body_height(height, has_prompt);
        let sidebar_width = sidebar_width(width, has_sidebar);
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
            Some(DetailLayout { top, body })
        });
        let header = (has_header && primary.height > 1).then(|| Rect {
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
            !frame.sidebar.is_empty(),
            frame.prompt.is_some(),
            frame.column_header.is_some(),
            frame.metadata.len(),
            frame.split.as_ref(),
        )
    }
}

pub fn primary_body_size(width: u16, height: u16, frame: &Frame) -> (u16, u16) {
    Layout::frame(width, height, frame).primary.size()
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
        has_sidebar,
        has_prompt,
        has_header,
        0,
        Some(split),
    )
    .detail
    .map_or((0, 0), |detail| detail.body.size())
}

fn pointer_event(frame: &Frame, size: (u16, u16), event: FullscreenMouseEvent) -> Option<Pointer> {
    let wheel = match event.kind {
        MouseEventKind::Down(MouseButton::Left) => None,
        MouseEventKind::ScrollUp => Some(-1),
        MouseEventKind::ScrollDown => Some(1),
        _ => return None,
    };
    let layout = Layout::frame(size.0, size.1, frame);
    let x = usize::from(event.column);
    let y = usize::from(event.row);
    let pane = |pane, row| {
        let action = if let Some(amount) = wheel {
            PointerAction::Scroll(amount)
        } else {
            PointerAction::Click(row?)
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
            (row < frame.lines.len()).then_some(row),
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

#[derive(Clone, Copy, Default)]
struct Ink {
    foreground: Option<Color>,
    background: Option<Color>,
    weight: Weight,
}

const CHROME: Ink = Ink {
    foreground: Some(Color::Cyan),
    background: None,
    weight: Weight::Bold,
};

const SECONDARY: Ink = Ink {
    foreground: Some(Color::Grey),
    background: None,
    weight: Weight::Normal,
};

const SELECTED: Ink = Ink {
    foreground: Some(Color::White),
    background: Some(Color::AnsiValue(24)),
    weight: Weight::Normal,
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

fn rule(rect: Rect, direction: SplitPlacement) -> AnyElement<'static> {
    let bar = match direction {
        SplitPlacement::Right => "│".to_owned(),
        SplitPlacement::Bottom => "─".repeat(rect.width),
    };
    let ink = Ink {
        foreground: Some(Color::DarkGrey),
        ..Ink::default()
    };
    region(
        rect,
        (0..rect.height)
            .map(|_| line(&bar, rect.width, ink))
            .collect(),
    )
}

fn render_frame(frame: &Frame, width: u16, height: u16) -> AnyElement<'static> {
    let layout = Layout::frame(width, height, frame);
    let width = usize::from(width);
    let height = usize::from(height);
    let mut regions = Vec::new();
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
    if top_rows > 0 {
        bar(0, &frame.title, CHROME);
    }
    if top_rows > 1 {
        bar(top_rows.saturating_sub(2).max(1), &frame.status, SECONDARY);
    }
    if top_rows > 2 {
        bar(top_rows - 1, &frame.help, SECONDARY);
    }
    if let Some(prompt) = frame.prompt.as_ref().filter(|_| show_prompt) {
        bar(height - 1, prompt, CHROME);
    }

    if layout.sidebar.width > 0 {
        regions.push(region(
            layout.sidebar,
            frame
                .sidebar
                .iter()
                .take(layout.sidebar.height)
                .map(|text| line(text, layout.sidebar.width, SECONDARY))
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
            vec![line(header.1, header.0.width, CHROME)],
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
    regions.push(region(
        primary,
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
                    Ink::default()
                };
                line(text, primary.width, ink)
            })
            .collect(),
    ));

    if let Some((rect, direction)) = layout.split_rule {
        regions.push(rule(rect, direction));
    }
    if let Some((detail, split)) = layout.detail.zip(frame.split.as_ref()) {
        let mut top = Vec::new();
        if detail.top.height > 0 && !split.title.is_empty() {
            top.push(line(&split.title, detail.top.width, CHROME));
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
                .map(|text| line(text, detail.body.width, Ink::default()))
                .collect(),
        ));
    }

    element! {
        View(width: width as u32, height: height as u32) {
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
        let mut cache = WrappedText::new(11);
        assert_eq!(cache.width(), 11);
        assert!(cache.through(&text, 0).is_empty());
        assert_eq!(cache.next_line, Some(0));

        assert_eq!(cache.through(&text, 2).len(), 2);
        assert_eq!(cache.rows.len(), 2);
        let line = cache.line.as_ref().unwrap();
        assert!(line.next_byte < 128);
        assert!(line.cursor.cur_cursor() < line.clean.len());

        let expected: Vec<_> = text
            .split('\n')
            .flat_map(|line| wrap_line(line, 11))
            .collect();
        assert_eq!(cache.through(&text, 2), &expected[..2]);
        assert_eq!(cache.through(&text, 217), &expected[..217]);
        assert_eq!(cache.through(&text, 3), &expected[..3]);
        assert_eq!(cache.rows.len(), 217);
        assert_eq!(cache.through(&text, usize::MAX), expected);
        assert!(cache.line.is_none());
        assert_eq!(cache.next_line, None);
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
    fn right_split_aligns_headers_metadata_and_pointer_rows() {
        let mut frame = split_fixture(SplitPlacement::Right);
        frame.revision = 7;
        let size = (80, 12);
        let layout = Layout::frame(size.0, size.1, &frame);
        let body = layout.detail.as_ref().unwrap().body;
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

        let hit = |kind, col, row| {
            pointer_event(
                &frame,
                size,
                FullscreenMouseEvent::new(kind, col as u16, row as u16),
            )
        };
        let left = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(
            hit(left, layout.primary.x, layout.primary.y),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Primary,
                action: PointerAction::Click(5)
            })
        );
        assert_eq!(
            hit(left, body.x, body.y),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Detail,
                action: PointerAction::Click(4)
            })
        );
        assert_eq!(
            hit(left, 0, 2),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Sidebar,
                action: PointerAction::Click(1)
            })
        );
        assert_eq!(hit(left, 0, 3), None);
        assert_eq!(hit(left, body.x - 1, body.y), None);
        assert_eq!(hit(left, body.x, body.y - 1), None);
        assert_eq!(
            hit(MouseEventKind::ScrollDown, body.x, body.y - 1),
            Some(Pointer {
                revision: 7,
                pane: PointerPane::Detail,
                action: PointerAction::Scroll(1)
            })
        );
        let mut view = render_frame(&frame, size.0, size.1);
        let rendered = view.to_string();
        let rows: Vec<_> = rendered.lines().collect();
        assert!(rows[1].contains("Date  Subject"));
        assert!(rows[1].contains("Message preview"));
        assert!(rows[2].contains("From: test@example.test"));
        assert!(rows[4].contains("Body line 04"));
        assert!(!rendered.contains("Body line 03"));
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
        let layout = Layout::frame(70, 10, &frame);
        let mut view = render_frame(&frame, 70, 10);
        let rendered = view.to_string();
        let rows = rendered.lines().collect::<Vec<_>>();
        assert!(rows[1].contains("From: sender"));
        assert!(rows[2].contains("To: mailbox"));
        assert!(rows[3].contains("Thread 05"));
        assert_eq!(
            pointer_event(
                &frame,
                (70, 10),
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
