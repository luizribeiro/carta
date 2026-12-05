use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use iocraft::prelude::*;
use smol::channel::Sender;
use umux::{
    Direction, Pane, Placement, PlacementError, Shared, Workspace, WorkspaceEvent, use_shared,
    use_workspace,
};

use crate::terminal::{self, Frame, Input, PointerPane, SplitPlacement, WorkspacePane};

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
    layout_revision: u64,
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
            layout_revision: 0,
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
            self.state.update(|state| {
                state.layout = layout;
                state.layout_revision = state.layout_revision.wrapping_add(1);
            });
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
    let workspace = use_workspace(&hooks);
    let state = use_shared(&mut hooks, &props.ui.state);
    let extent = use_shared(&mut hooks, &workspace.extent()).map(|extent| extent.size());
    let snapshot = use_shared(&mut hooks, &workspace.snapshot());
    let mut columns = hooks.use_ref(|| 80);
    if let Some(size) = extent {
        columns.set(size.columns);
    }
    let columns = columns.get();

    let inputs = props.ui.inputs.clone();
    hooks.use_effect(
        move || {
            if let Some(size) = extent {
                let _ = inputs.try_send(Input::Resize(size.columns, size.rows));
            }
        },
        extent.map(|size| (size.columns, size.rows)),
    );
    let mut native_reader_closed = hooks.use_ref(|| false);
    let mut events = workspace.subscribe();
    let inputs = props.ui.inputs.clone();
    hooks.use_future(async move {
        while !events.is_closed() {
            if matches!(events.recv().await, Ok(WorkspaceEvent::Closed { id, by_host: true }) if id == READER) {
                native_reader_closed.set(true);
                let _ = inputs.try_send(Input::ReaderClosed);
            }
        }
    });
    let inputs = props.ui.inputs.clone();
    let interval = props.interval;
    hooks.use_future(async move {
        if let Some(interval) = interval {
            loop {
                smol::Timer::after(interval).await;
                if inputs.try_send(Input::Tick).is_err() {
                    return;
                }
            }
        }
    });
    let quit = workspace.clone();
    hooks.use_effect(
        move || {
            if state.quit {
                let _ = quit.quit();
            }
        },
        state.quit,
    );

    let placement = state.layout.map(|layout| layout.placement(columns));
    let primary = workspace.clone();
    let threads_open = snapshot.panes.iter().any(|pane| pane.id == THREADS);
    let reader_open = snapshot.panes.iter().any(|pane| pane.id == READER);
    let restore_threads = !threads_open && reader_open && placement.is_none() && !state.quit;
    hooks.use_effect(
        move || {
            if restore_threads {
                let _ = primary.open(THREADS);
            }
        },
        restore_threads,
    );
    let reader = workspace.clone();
    hooks.use_effect(
        move || {
            if native_reader_closed.get() && state.layout.is_some() {
                native_reader_closed.set(false);
                let _ = reader.open(READER);
            }
        },
        state.layout_revision,
    );
    let reflow = hooks.use_async_handler(move |placement| {
        let workspace = workspace.clone();
        async move {
            if let Err(error) = workspace.place(READER, placement).await
                && !matches!(error, PlacementError::PaneUnavailable(_))
            {
                eprintln!("Carta reader placement: {error}");
            }
        }
    });
    let both_open = threads_open && reader_open;
    let live_placement = placement.clone();
    hooks.use_effect(
        move || {
            if both_open && let Some(placement) = live_placement {
                reflow(placement);
            }
        },
        (both_open, state.layout),
    );

    element! {
        Workspace {
            Pane(key: THREADS, id: THREADS, title: "Carta") {
                CartaPane(ui: props.ui.clone(), pane: WorkspacePane::Primary, columns: columns)
            }
            #((placement.is_some() || restore_threads).then(|| element! {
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
            TerminalEvent::BracketedPaste(text) => Input::Paste(text),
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
