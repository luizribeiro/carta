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
