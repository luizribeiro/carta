use std::{io, ops::ControlFlow, time::Duration};

use anyhow::Result;
use smol::channel::{self, Receiver};
use umux::{Host, Launch, QuitPolicy};

use super::{Worker, drive, rex_editor::RexEditor, workspace::Ui};
use crate::{
    app::{App, AppUpdate},
    terminal::{ExitReason, Input},
};

pub(crate) fn run(
    mut launch: Launch,
    start: impl FnOnce() -> Result<(App, Option<Duration>)>,
) -> Result<()> {
    let mut start = Some(start);
    let mut resumed = None;
    loop {
        let mut worker = None;
        let terminal = launch.run(Host::Auto, QuitPolicy::Application, || {
            let (mut app, interval) = match resumed.take() {
                Some(ready) => ready,
                None => {
                    start.take().expect("Carta startup runs once")().map_err(io::Error::other)?
                }
            };
            let rex = RexEditor::discover().map_err(io::Error::other)?;
            app.enable_workspace();
            let (inputs, events) = channel::unbounded();
            let ui = Ui::new(app.frame(), inputs.clone());
            let view = ui.view(interval);
            worker = Some(Worker::spawn(inputs, move || {
                let _shutdown = QuitOnDrop(&ui);
                let exit = drive(&mut app, events, |app, inputs, update| {
                    update_workspace(app, inputs, update, &ui, rex.as_ref())
                });
                (app, interval, exit)
            })?);
            Ok(view)
        });
        let result = worker.map(Worker::finish).transpose();
        terminal?;
        let Some((mut app, interval, Some(ExitReason::Suspend))) = result? else {
            return Ok(());
        };
        while app.has_external() {
            app.run_external();
        }
        resumed = Some((app, interval));
        launch = umux::bootstrap()?.expect("embedded launch remains an application invocation");
    }
}

struct QuitOnDrop<'a>(&'a Ui);

impl Drop for QuitOnDrop<'_> {
    fn drop(&mut self) {
        self.0.quit();
    }
}

fn update_workspace(
    app: &mut App,
    inputs: &Receiver<Input>,
    update: AppUpdate,
    ui: &Ui,
    rex: Option<&RexEditor>,
) -> ControlFlow<ExitReason> {
    match update {
        AppUpdate::Keep => return ControlFlow::Continue(()),
        AppUpdate::Redraw => {}
        AppUpdate::Exit => return ControlFlow::Break(ExitReason::Exit),
        AppUpdate::Suspend => {
            let Some(rex) = rex else {
                return ControlFlow::Break(ExitReason::Suspend);
            };
            ui.editing(true);
            while app.has_external() {
                app.run_external_with_editor(|editor| rex.run(editor));
            }
            while let Ok(input) = inputs.try_recv() {
                if matches!(
                    input,
                    Input::Resize(..) | Input::PaneResize(..) | Input::ReaderClosed
                ) {
                    app.update(input);
                }
            }
        }
    }
    ui.publish(app.frame());
    ui.editing(false);
    ControlFlow::Continue(())
}
