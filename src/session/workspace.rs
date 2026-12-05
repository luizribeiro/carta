use std::time::Duration;
use umux::{Pane, Workspace};

use crate::terminal::{PointerPane, WorkspacePane};
use iocraft::prelude::*;
use umux::use_shared;

use crate::terminal::Input;
use smol::channel::Sender;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use umux::Shared;

use crate::terminal::{self, Frame, SplitPlacement};
use umux::{Direction, Placement};

const THREADS: &str = "threads";

const READER: &str = "reader";

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct ReaderLayout {
    placement: SplitPlacement,
    percent: u16,
    sidebar: bool,
}

impl ReaderLayout {
    fn frame(frame: &Frame) -> Option<Self> {
        let split = frame.split.as_ref()?;
        Some(Self {
            placement: split.placement,
            percent: split.percent,
            sidebar: split.placement == SplitPlacement::Right && !frame.sidebar.is_empty(),
        })
    }

    fn placement(self, columns: u16) -> Placement {
        let percent = usize::from(self.percent.clamp(15, 85));
        match self.placement {
            SplitPlacement::Right => {
                let total = usize::from(columns.saturating_sub(1)).max(1);
                let content = terminal::content_width(columns, self.sidebar).saturating_sub(1);
                let share = (percent * content + total / 2) / total;
                Placement::new(THREADS, Direction::Right, share.clamp(1, 99) as u8)
            }
            SplitPlacement::Bottom => Placement::new(THREADS, Direction::Below, percent as u8),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WorkspaceState {
    layout: Option<ReaderLayout>,
    quit: bool,
}

#[derive(Clone)]
pub(super) struct Ui {
    frame: Shared<Arc<Frame>>,
    state: Shared<WorkspaceState>,
    inputs: Sender<Input>,
    editing: Arc<AtomicBool>,
}

impl Ui {
    pub(super) fn new(frame: Frame, inputs: Sender<Input>) -> Self {
        let state = WorkspaceState {
            layout: ReaderLayout::frame(&frame),
            quit: false,
        };
        Self {
            frame: Shared::new(Arc::new(frame)),
            state: Shared::new(state),
            inputs,
            editing: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn view(&self, interval: Option<Duration>) -> AnyElement<'static> {
        element!(CartaWorkspace(ui: self.clone(), interval: interval)).into_any()
    }

    pub(super) fn publish(&self, frame: Frame) {
        let layout = ReaderLayout::frame(&frame);
        self.frame.set(Arc::new(frame));
        if self.state.get().layout != layout {
            self.state.update(|state| state.layout = layout);
        }
    }

    pub(super) fn quit(&self) {
        self.state.update(|state| state.quit = true);
    }

    pub(super) fn editing(&self, active: bool) {
        self.editing.store(active, Ordering::Release);
    }
}

#[derive(Props)]
struct WorkspaceProps {
    #[iocraft(required)]
    ui: Ui,
    interval: Option<Duration>,
}

#[component]
fn CartaWorkspace(mut hooks: Hooks, props: &WorkspaceProps) -> impl Into<AnyElement<'static>> {
    let state = use_shared(&mut hooks, &props.ui.state);
    let columns = 80;
    let placement = state.layout.map(|layout| layout.placement(columns));

    element! {
        Workspace {
            Pane(key: THREADS, id: THREADS, title: "Carta") {
                CartaPane(ui: props.ui.clone(), pane: WorkspacePane::Primary, columns: columns)
            }
            #(placement.is_some().then(|| element! {
                Pane(key: READER, id: READER, title: "Carta Reader", placement: placement) {
                    CartaPane(ui: props.ui.clone(), pane: WorkspacePane::Reader, columns: columns)
                }
            }))
        }
    }
}

#[derive(Props)]
struct PaneProps {
    #[iocraft(required)]
    ui: Ui,
    #[iocraft(required)]
    pane: WorkspacePane,
    columns: u16,
}

#[component]
fn CartaPane(mut hooks: Hooks, props: &PaneProps) -> impl Into<AnyElement<'static>> {
    let size = hooks.use_terminal_size();
    let frame = use_shared(&mut hooks, &props.ui.frame);
    let inputs = props.ui.inputs.clone();
    let pane = props.pane;
    let target = match pane {
        WorkspacePane::Primary => PointerPane::Primary,
        WorkspacePane::Reader => PointerPane::Detail,
    };
    hooks.use_effect(
        move || {
            if size.0 != 0 && size.1 != 0 {
                let _ = inputs.try_send(Input::PaneResize(target, size.0, size.1));
            }
        },
        size,
    );
    let ui = props.ui.clone();
    let displayed = frame.clone();
    let columns = props.columns;
    hooks.use_terminal_events(move |event| {
        if ui.editing.load(Ordering::Acquire) {
            return;
        }
        let input = match event {
            TerminalEvent::Key(key) if key.kind != KeyEventKind::Release => Input::Key(key),
            TerminalEvent::FullscreenMouse(event) => {
                let Some(pointer) =
                    terminal::pane_pointer_event(&displayed, pane, size, columns, event)
                else {
                    return;
                };
                Input::Pointer(pointer)
            }
            _ => return,
        };
        let _ = ui.inputs.try_send(input);
    });
    terminal::render_pane(&frame, pane, size, columns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_share_excludes_the_mailbox_sidebar() {
        let mut layout = ReaderLayout {
            placement: SplitPlacement::Right,
            percent: 59,
            sidebar: true,
        };
        assert_eq!(
            layout.placement(160),
            Placement::new(THREADS, Direction::Right, 47)
        );
        layout.sidebar = false;
        assert_eq!(
            layout.placement(160),
            Placement::new(THREADS, Direction::Right, 59)
        );
        layout.sidebar = true;
        layout.placement = SplitPlacement::Bottom;
        assert_eq!(
            layout.placement(159),
            Placement::new(THREADS, Direction::Below, 59)
        );
    }
}
