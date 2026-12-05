use crate::{
    app::{App, AppUpdate, ReaderResult, WriteResult},
    backend::Row,
    compose::OutgoingAttachment,
    loader::LoadResult,
    terminal::Input,
    viewport::PreviewResult,
};
use anyhow::{Result, anyhow};
use smol::channel::{Receiver, Sender};
use std::{
    io,
    ops::ControlFlow,
    thread::{self, JoinHandle},
};

mod launch;
mod rex_editor;
mod workspace;

pub(crate) use launch::run;

enum Event {
    Input(Input),
    Mailbox(LoadResult<Vec<Row>>),
    Reader(LoadResult<ReaderResult>),
    OutgoingAttachment(LoadResult<OutgoingAttachment>),
    OutgoingAttachmentWorkerStopped,
    TextPreview(PreviewResult),
    TextPreviewWorkerStopped,
    Write(WriteResult),
    Closed,
}

struct Worker<T> {
    inputs: Sender<Input>,
    task: JoinHandle<T>,
}

impl<T: Send + 'static> Worker<T> {
    fn spawn(inputs: Sender<Input>, run: impl FnOnce() -> T + Send + 'static) -> io::Result<Self> {
        let task = thread::Builder::new()
            .name("carta-session".into())
            .spawn(run)?;
        Ok(Self { inputs, task })
    }

    fn finish(self) -> Result<T> {
        self.inputs.close();
        self.task
            .join()
            .map_err(|_| anyhow!("Carta session stopped unexpectedly"))
    }
}

fn drive<T>(
    app: &mut App,
    inputs: Receiver<Input>,
    mut handle: impl FnMut(&mut App, &Receiver<Input>, AppUpdate) -> ControlFlow<T>,
) -> Option<T> {
    let mailboxes = app.mailbox_results();
    let readers = app.reader_results();
    let mut attachments = Some(app.outgoing_attachment_results());
    let mut previews = Some(app.text_preview_results());
    let writes = app.write_results();
    smol::block_on(async {
        loop {
            let input = async { inputs.recv().await.map_or(Event::Closed, Event::Input) };
            let mailbox = async { mailboxes.recv().await.map_or(Event::Closed, Event::Mailbox) };
            let thread = async { readers.recv().await.map_or(Event::Closed, Event::Reader) };
            let attachment = async {
                match &attachments {
                    Some(results) => results.recv().await.map_or(
                        Event::OutgoingAttachmentWorkerStopped,
                        Event::OutgoingAttachment,
                    ),
                    None => std::future::pending().await,
                }
            };
            let write = async { writes.recv().await.map_or(Event::Closed, Event::Write) };
            let preview = async {
                match &previews {
                    Some(results) => results
                        .recv()
                        .await
                        .map_or(Event::TextPreviewWorkerStopped, Event::TextPreview),
                    None => std::future::pending().await,
                }
            };
            let background = smol::future::race(
                smol::future::race(mailbox, thread),
                smol::future::race(write, smol::future::race(attachment, preview)),
            );
            let update = match smol::future::race(input, background).await {
                Event::Input(input) => apply_inputs(input, &inputs, |input| app.update(input)),
                Event::Mailbox(result) => app.mailbox_loaded(result),
                Event::Reader(result) => app.reader_loaded(result),
                Event::OutgoingAttachment(result) => app.outgoing_attachment_loaded(result),
                Event::OutgoingAttachmentWorkerStopped => {
                    attachments = None;
                    app.outgoing_attachment_worker_stopped()
                }
                Event::TextPreview(result) => app.text_preview_loaded(result),
                Event::TextPreviewWorkerStopped => {
                    previews = None;
                    app.text_preview_worker_stopped()
                }
                Event::Write(result) => app.write_finished(result),
                Event::Closed => break None,
            };
            if let ControlFlow::Break(result) = handle(app, &inputs, update) {
                break Some(result);
            }
        }
    })
}

fn apply_inputs(
    first: Input,
    inputs: &Receiver<Input>,
    mut apply: impl FnMut(Input) -> AppUpdate,
) -> AppUpdate {
    let reader_closed = matches!(first, Input::ReaderClosed);
    let mut update = apply(first);
    if reader_closed {
        return update;
    }
    for _ in 1..32 {
        if matches!(update, AppUpdate::Exit | AppUpdate::Suspend) {
            break;
        }
        let Ok(input) = inputs.try_recv() else {
            break;
        };
        let reader_closed = matches!(input, Input::ReaderClosed);
        let next = apply(input);
        if next != AppUpdate::Keep {
            update = next;
        }
        if reader_closed {
            break;
        }
    }
    update
}

#[cfg(test)]
mod tests {
    use super::*;
    use smol::channel;

    #[test]
    fn finishing_worker_closes_input_and_returns_its_result() -> Result<()> {
        let (inputs, events) = channel::unbounded();
        inputs.try_send(Input::Tick)?;
        let worker = Worker::spawn(inputs.clone(), move || {
            matches!(events.recv_blocking(), Ok(Input::Tick))
        })?;
        assert!(worker.finish()?);
        assert!(inputs.is_closed());
        Ok(())
    }

    #[test]
    fn input_burst_keeps_redraws_and_stops_at_suspend() {
        let (send, inputs) = channel::unbounded();
        assert!(send.try_send(Input::Tick).is_ok());
        assert_eq!(
            apply_inputs(Input::Resize(100, 25), &inputs, |input| match input {
                Input::Resize(..) => AppUpdate::Redraw,
                _ => AppUpdate::Keep,
            }),
            AppUpdate::Redraw
        );
        assert!(send.try_send(Input::Resize(100, 25)).is_ok());
        assert!(send.try_send(Input::Tick).is_ok());
        assert_eq!(
            apply_inputs(Input::Tick, &inputs, |input| match input {
                Input::Resize(..) => AppUpdate::Suspend,
                _ => AppUpdate::Keep,
            }),
            AppUpdate::Suspend
        );
        assert!(matches!(inputs.try_recv(), Ok(Input::Tick)));
    }
}
