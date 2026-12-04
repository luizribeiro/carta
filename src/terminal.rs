use iocraft::prelude::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Default)]
pub struct Frame {
    pub title: String,
    pub lines: Vec<String>,
    pub selected: Option<usize>,
    pub status: String,
    pub help: String,
    pub prompt: Option<String>,
    pub sidebar: Vec<String>,
    pub scroll: usize,
}

pub enum Input {
    Key(iocraft::KeyEvent),
    Resize(u16, u16),
    Tick,
}

pub enum Update {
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
    fn handle(&mut self, input: Input) -> Option<Frame> {
        if self.exit.is_some() {
            return None;
        }
        self.exit = Some(match (self.update)(input) {
            Update::Continue(frame) => return Some(frame),
            Update::Exit => ExitReason::Exit,
            Update::Suspend => ExitReason::Suspend,
        });
        None
    }
}

#[derive(Default, Props)]
struct TerminalProps {
    initial: Frame,
    interval: Option<Duration>,
    session: Option<Arc<Mutex<Session>>>,
}

struct Display {
    size: (u16, u16),
    frame: Option<Frame>,
}

fn dispatch(mut display: State<Display>, session: &Mutex<Session>, input: Input) {
    let mut size = display.read().size;
    if let Input::Resize(width, height) = input {
        if size == (width, height) || width == 0 || height == 0 {
            return;
        }
        size = (width, height);
    }
    let frame = session.lock().unwrap().handle(input);
    display.set(Display { size, frame });
}

#[component]
fn Terminal(props: &TerminalProps, mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let session = props.session.as_ref().expect("terminal session").clone();
    let display = hooks.use_state(|| {
        let size = crossterm::terminal::size().unwrap_or_default();
        let frame = if size.0 == 0 || size.1 == 0 {
            Some(props.initial.clone())
        } else {
            session
                .lock()
                .unwrap()
                .handle(Input::Resize(size.0, size.1))
        };
        Display { size, frame }
    });
    let event_session = session.clone();
    hooks.use_terminal_events(move |event| {
        let input = match event {
            TerminalEvent::Key(key) if key.kind != KeyEventKind::Release => Input::Key(key),
            TerminalEvent::Resize(width, height) => Input::Resize(width, height),
            _ => return,
        };
        dispatch(display, &event_session, input);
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

pub fn run(
    initial: Frame,
    interval: Option<Duration>,
    update: impl FnMut(Input) -> Update + Send + 'static,
) -> anyhow::Result<ExitReason> {
    let session = Arc::new(Mutex::new(Session {
        update: Box::new(update),
        exit: None,
    }));
    let mut terminal =
        element!(Terminal(initial: initial, interval: interval, session: Some(session.clone())));
    smol::block_on(
        terminal
            .fullscreen()
            .disable_mouse_capture()
            .ignore_ctrl_c(),
    )?;
    let exit = session.lock().unwrap().exit.unwrap_or(ExitReason::Exit);
    Ok(exit)
}

pub fn body_height(height: u16, has_prompt: bool) -> usize {
    usize::from(height).saturating_sub(3 + usize::from(has_prompt))
}

fn first_visible_line(frame: &Frame, rows: usize) -> usize {
    let max_start = frame.lines.len().saturating_sub(rows);
    let start = frame.scroll.min(max_start);
    match frame.selected.filter(|index| *index < frame.lines.len()) {
        Some(index) if rows > 0 => start.clamp((index + 1).saturating_sub(rows), index),
        _ => start,
    }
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

pub fn wrap_line(line: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let clean = clean_line(line);
    let mut lines = Vec::new();
    let mut output = String::new();
    let mut column = 0;
    for grapheme in clean.graphemes(true) {
        if column == width && grapheme.width() != 0 {
            lines.push(std::mem::take(&mut output));
            column = 0;
        }
        let cells = if grapheme == "\t" {
            (8 - column % 8).min(width - column)
        } else {
            grapheme.width()
        };
        if cells == 0 && column == 0 {
            continue;
        }
        if column + cells > width {
            if column != 0 {
                lines.push(std::mem::take(&mut output));
                column = 0;
            }
            if cells > width {
                output.push('�');
                column = 1;
                continue;
            }
        }
        if grapheme == "\t" {
            output.extend(std::iter::repeat_n(' ', cells));
        } else {
            output.push_str(grapheme);
        }
        column += cells;
    }
    lines.push(output);
    lines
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

fn render_frame(frame: &Frame, width: u16, height: u16) -> AnyElement<'static> {
    let has_sidebar = !frame.sidebar.is_empty();
    let main_width = content_width(width, has_sidebar);
    let width = usize::from(width);
    let sidebar_width = sidebar_width(width, has_sidebar);
    let rows = body_height(height, frame.prompt.is_some());
    let start = first_visible_line(frame, rows);
    let show_prompt = frame.prompt.is_some() && height > 0;
    let top_rows = height - u16::from(show_prompt);

    element! {
        View(width: width as u32, height: u32::from(height), flex_direction: FlexDirection::Column) {
            #(if top_rows > 0 {
                Some(element!(Text(
                    content: clip_line(&frame.title, width),
                    color: Color::Cyan,
                    weight: Weight::Bold,
                    wrap: TextWrap::NoWrap,
                )))
            } else { None })
            View(height: rows as u32, flex_shrink: 0.0) {
                #(if sidebar_width > 0 {
                    Some(element! {
                        View(width: sidebar_width as u32, flex_direction: FlexDirection::Column, flex_shrink: 0.0) {
                            #(frame.sidebar.iter().take(rows).map(|line| element!(Text(
                                content: clip_line(line, sidebar_width),
                                color: Color::Cyan,
                                wrap: TextWrap::NoWrap,
                            ))))
                        }
                    })
                } else { None })
                #(if sidebar_width > 0 {
                    Some(element! {
                        View(width: 1, flex_direction: FlexDirection::Column, flex_shrink: 0.0) {
                            #((0..rows).map(|_| element!(Text(content: "│", color: Color::DarkGrey))))
                        }
                    })
                } else { None })
                View(width: main_width as u32, flex_direction: FlexDirection::Column, flex_shrink: 0.0) {
                    #(frame.lines.iter().enumerate().skip(start).take(rows).map(|(index, line)| {
                        let selected = frame.selected == Some(index);
                        element! {
                            View(
                                height: 1,
                                background_color: selected.then_some(Color::Cyan),
                                flex_shrink: 0.0,
                            ) {
                                Text(
                                    content: clip_line(line, main_width),
                                    color: selected.then_some(Color::Black),
                                    wrap: TextWrap::NoWrap,
                                )
                            }
                        }
                    }))
                }
            }
            #(if top_rows > 1 {
                Some(element!(Text(content: clip_line(&frame.status, width), wrap: TextWrap::NoWrap)))
            } else { None })
            #(if top_rows > 2 {
                Some(element!(Text(
                    content: clip_line(&frame.help, width),
                    color: Color::Grey,
                    wrap: TextWrap::NoWrap,
                )))
            } else { None })
            #(frame.prompt.as_ref().filter(|_| show_prompt).map(|prompt| element!(Text(
                content: clip_line(prompt, width),
                weight: Weight::Bold,
                wrap: TextWrap::NoWrap,
            ))))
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
}
