mod app;
mod backend;
mod compose;
mod config;
mod draft;
mod folders;
#[cfg(test)]
mod loader;
mod mail_moves;
mod operations;
mod terminal;

use anyhow::{Context, Result, ensure};
use app::App;
use config::Config;
use std::{
    io::IsTerminal,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use terminal::ExitReason;

mod generated {
    use carta_codegen::*;
    include!(concat!(env!("OUT_DIR"), "/carta.rs"));
}

fn main() -> Result<()> {
    let mut arguments = std::env::args_os().skip(1);
    let mut profile = None;
    let mut read_only = false;
    let mut check_config = false;
    let mut initial_query = None;
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--config") => {
                profile = Some(PathBuf::from(
                    arguments.next().context("expected a profile path")?,
                ))
            }
            Some("--read-only") => read_only = true,
            Some("--check-config") => check_config = true,
            Some("--query") => {
                initial_query = Some(
                    arguments
                        .next()
                        .context("expected a Notmuch query")?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("query must be UTF-8"))?,
                )
            }
            Some("--help" | "-h") => {
                println!("carta [--config PATH] [--check-config] [--read-only] [--query QUERY]");
                return Ok(());
            }
            _ => anyhow::bail!("unknown argument {argument:?}. Run carta --help."),
        }
    }

    let config = Config::load(profile.as_deref(), read_only)?;
    let read_only = config.read_only;
    let refresh = config.refresh_seconds.unwrap_or(generated::REFRESH_SECONDS);
    let interval = (refresh != 0).then(|| Duration::from_secs(refresh));
    ensure!(
        interval.is_none_or(|interval| Instant::now().checked_add(interval).is_some()),
        "refresh interval is too large"
    );
    if check_config {
        println!(
            "Profile valid: {} accounts ({}).",
            config.accounts.len(),
            if read_only {
                "read-only"
            } else {
                "writes enabled"
            }
        );
        return Ok(());
    }
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "Carta requires a terminal"
    );
    let mut app = App::new(config, read_only, initial_query)?;
    loop {
        let first_frame = app.frame();
        let shared = Arc::new(Mutex::new(app));
        let callback_app = Arc::clone(&shared);
        let result = terminal::run(first_frame, interval, move |input| {
            callback_app.lock().unwrap().update(input)
        })?;
        app = Arc::try_unwrap(shared)
            .map_err(|_| anyhow::anyhow!("terminal still holds application state"))?
            .into_inner()?;
        match result {
            ExitReason::Exit => return Ok(()),
            ExitReason::Suspend => {
                while app.has_external() {
                    app.run_external();
                }
            }
        }
    }
}
