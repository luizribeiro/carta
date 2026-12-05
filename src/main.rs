mod app;
mod backend;
mod calendar;
mod compose;
mod config;
mod draft;
mod flowed;
mod folders;
mod loader;
mod mail_moves;
mod operations;
mod session;
mod terminal;
mod viewport;

use anyhow::{Context, Result, ensure};
use config::Config;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

mod generated {
    use carta_codegen::*;
    include!(concat!(env!("OUT_DIR"), "/carta.rs"));
}

fn main() -> Result<()> {
    let Some(launch) = umux::bootstrap()? else {
        return Ok(());
    };
    let mut arguments = launch.args_os().skip(1);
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
                        .to_str()
                        .context("query must be UTF-8")?
                        .to_owned(),
                )
            }
            Some("--help" | "-h") => {
                println!("carta [--config PATH] [--check-config] [--read-only] [--query QUERY]");
                return Ok(());
            }
            _ => anyhow::bail!("unknown argument {argument:?}. Run carta --help."),
        }
    }
    drop(arguments);

    if check_config {
        let config = Config::load(profile.as_deref(), read_only)?;
        refresh_interval(&config)?;
        println!(
            "Profile valid: {} accounts ({}).",
            config.accounts.len(),
            if config.read_only {
                "read-only"
            } else {
                "writes enabled"
            }
        );
        return Ok(());
    }
    session::run(launch, move || {
        let config = Config::load(profile.as_deref(), read_only)?;
        let interval = refresh_interval(&config)?;
        let read_only = config.read_only;
        let app = app::App::new(config, read_only, initial_query)?;
        Ok((app, interval))
    })
}

fn refresh_interval(config: &Config) -> Result<Option<Duration>> {
    let refresh = config.refresh_seconds.unwrap_or(generated::REFRESH_SECONDS);
    let interval = (refresh != 0).then(|| Duration::from_secs(refresh));
    ensure!(
        interval.is_none_or(|interval| Instant::now().checked_add(interval).is_some()),
        "refresh interval is too large"
    );
    Ok(interval)
}
