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
