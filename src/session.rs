use crate::{
    app::{App, LoadedThread, MarkedRead},
    backend::Row,
    config::Config,
    loader::LoadResult,
    terminal::{self, ExitReason, Frame, Input, Update},
};
use anyhow::{Result, anyhow};
use smol::channel::{self, Receiver, Sender};
use std::{thread, time::Duration};

enum Event {
    Input(Input),
    Mailbox(LoadResult<Vec<Row>>),
    Thread(LoadResult<LoadedThread>),
    MarkedRead(MarkedRead),
    Closed,
}

pub fn run(
    config: Config,
    read_only: bool,
    initial_query: Option<String>,
    interval: Option<Duration>,
) -> Result<()> {
    let mut initialization = Some((config, read_only, initial_query));
    let mut resumed: Option<App> = None;
    loop {
        let first_frame = resumed.as_ref().map_or_else(
            || Frame {
                title: "Carta".into(),
                status: "Loading mailboxes…".into(),
                ..Frame::default()
            },
            App::frame,
        );
        let (input, events) = channel::unbounded();
        let (output, updates) = channel::unbounded();
        let ready = resumed.take();
        let startup = initialization.take();
        let worker = thread::Builder::new()
            .name("carta-session".into())
            .spawn(move || {
                let app = match (ready, startup) {
                    (Some(app), _) => Ok(app),
                    (None, Some((config, read_only, query))) => App::new(config, read_only, query),
                    (None, None) => Err(anyhow!("Carta session is missing its configuration")),
                };
                match app {
                    Ok(app) => Ok(drive(app, events, output)),
                    Err(error) => {
                        let _ = output.try_send(Update::Exit);
                        Err(error)
                    }
                }
            })?;
        let terminal = terminal::run_with_updates(first_frame, interval, updates, move |event| {
            if input.try_send(event).is_ok() {
                Update::Keep
            } else {
                Update::Exit
            }
        });
        let reason = terminal?;
        let mut app = worker
            .join()
            .map_err(|_| anyhow!("Carta session stopped unexpectedly"))??;
        match reason {
            ExitReason::Exit => return Ok(()),
            ExitReason::Suspend => {
                while app.has_external() {
                    app.run_external();
                }
                resumed = Some(app);
            }
        }
    }
}

fn drive(mut app: App, inputs: Receiver<Input>, updates: Sender<Update>) -> App {
    let mailboxes = app.mailbox_results();
    let threads = app.thread_results();
    let read_marks = app.read_mark_results();
    let _ = updates.try_send(Update::Continue(app.frame()));
    smol::block_on(async {
        loop {
            let input = async { inputs.recv().await.map_or(Event::Closed, Event::Input) };
            let mailbox = async { mailboxes.recv().await.map_or(Event::Closed, Event::Mailbox) };
            let thread = async { threads.recv().await.map_or(Event::Closed, Event::Thread) };
            let mark = async {
                read_marks
                    .recv()
                    .await
                    .map_or(Event::Closed, Event::MarkedRead)
            };
            let background = smol::future::race(smol::future::race(mailbox, thread), mark);
            let update = match smol::future::race(input, background).await {
                Event::Input(input) => app.update(input),
                Event::Mailbox(result) => app.mailbox_loaded(result),
                Event::Thread(result) => app.thread_loaded(result),
                Event::MarkedRead(mark) => app.read_mark_finished(mark),
                Event::Closed => break,
            };
            let finished = matches!(update, Update::Exit | Update::Suspend);
            if updates.try_send(update).is_err() || finished {
                break;
            }
        }
    });
    app
}
