mod cli;
mod event;
mod repository;
mod state;
mod watch;

use std::env;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::thread;

use cli::Options;
use event::Event;
use repository::Repository;
use state::{Action, Outcome, Store, step};

fn main() -> ExitCode {
    match execute() {
        Ok(outcome) => ExitCode::from(u8::from(outcome == Outcome::Fail)),
        Err(error) => {
            eprintln!("greenpoint: {error}");
            ExitCode::from(2)
        }
    }
}

fn execute() -> Result<Outcome, Box<dyn Error>> {
    let Some(mut options) = cli::parse(env::args_os().skip(1))? else {
        println!("{}", cli::USAGE);
        return Ok(Outcome::Pass);
    };
    let repository = Repository::open(&options.paths)?;
    let state_directory = repository.state_directory(options.slice.as_deref())?;
    let log_path = options
        .log
        .as_ref()
        .map(|path| repository.log_path(path))
        .transpose()?;
    if options.quiet {
        options.command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut log = log_path
        .as_ref()
        .map(|path| OpenOptions::new().create(true).append(true).open(path))
        .transpose()?;

    let Some(watch) = options.watch.take() else {
        return Ok(evaluate(
            &repository,
            &state_directory,
            &mut options,
            log.as_mut(),
        )?);
    };
    let root = fs::canonicalize(watch.directory)?;
    if !root.is_dir() {
        return Err(format!("watch path is not a directory: {}", root.display()).into());
    }
    let snapshot = || {
        let mut files = watch::snapshot(
            &root,
            &watch.extensions,
            log_path.as_deref(),
            |path| repository.is_metadata(path),
            |path| repository.is_ignored_directory(path),
        )?;
        for ignored in repository.ignored_paths(files.keys().map(PathBuf::as_path))? {
            files.remove(&ignored);
        }
        for tracked in repository.ignored_tracked_paths(&root)? {
            if !repository.is_metadata(&tracked) {
                watch::record_tracked(
                    &mut files,
                    tracked,
                    &root,
                    &watch.extensions,
                    log_path.as_deref(),
                )?;
            }
        }
        Ok(files)
    };
    let mut previous = watch::retry(watch.interval, snapshot)?;
    loop {
        watch::retry(watch.interval, || {
            evaluate(&repository, &state_directory, &mut options, log.as_mut())
        })?;
        loop {
            thread::sleep(watch.interval);
            let current = watch::retry(watch.interval, snapshot)?;
            if current != previous {
                previous = current;
                break;
            }
        }
    }
}

fn evaluate(
    repository: &Repository,
    state_directory: &Path,
    options: &mut Options,
    log: Option<&mut File>,
) -> io::Result<Outcome> {
    let lock = || {
        Store::lock(state_directory, options.lock_timeout)
            .map_err(|error| io::Error::new(error.kind(), format!("locking slice state: {error}")))
    };
    lock()?.read()?;
    let status = options.command.status()?;
    let outcome = if status.success() {
        Outcome::Pass
    } else {
        Outcome::Fail
    };
    let store = lock()?;
    let before = store.read()?;
    let (next, action) = step(before, outcome);
    let checkpoint = if action == Action::Commit && !options.dry_run {
        repository.commit(&options.message, options.allow_hooks, options.lock_timeout)
    } else {
        Ok(None)
    };
    let after = if checkpoint.is_ok() { next } else { before };
    if before != after {
        store.write(after)?;
    }

    let event = log.map(|log| {
        Event {
            before,
            after,
            outcome,
            action,
            sha: checkpoint.as_ref().ok().and_then(|sha| sha.as_deref()),
            exit_code: status.code(),
        }
        .append(log)
    });
    checkpoint?;
    if let Some(event) = event {
        event?;
    }
    Ok(outcome)
}
