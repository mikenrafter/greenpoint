mod cli;
mod event;
mod repository;
mod state;
mod watch;

use std::env;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io;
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
    if options.quiet {
        options.command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut log = options
        .log
        .as_ref()
        .map(|path| OpenOptions::new().create(true).append(true).open(path))
        .transpose()?;

    let Some(watch) = options.watch.take() else {
        let (outcome, checkpoint) = evaluate(&repository, &mut options, log.as_mut())?;
        checkpoint?;
        return Ok(outcome);
    };
    let root = fs::canonicalize(watch.directory)?;
    if !root.is_dir() {
        return Err(format!("watch path is not a directory: {}", root.display()).into());
    }
    let git_dir = fs::canonicalize(&repository.git_dir)?;
    let log_path = options.log.as_ref().map(fs::canonicalize).transpose()?;
    let snapshot = || watch::snapshot(&root, &watch.extensions, &git_dir, log_path.as_deref());
    let mut previous = snapshot()?;
    loop {
        let (_, checkpoint) = evaluate(&repository, &mut options, log.as_mut())?;
        if let Err(error) = checkpoint {
            eprintln!("greenpoint: {error}");
        }
        loop {
            thread::sleep(watch.interval);
            let current = snapshot()?;
            if current != previous {
                previous = current;
                break;
            }
        }
    }
}

fn evaluate(
    repository: &Repository,
    options: &mut Options,
    log: Option<&mut File>,
) -> io::Result<(Outcome, io::Result<()>)> {
    let store = Store::lock(&repository.git_dir).map_err(|error| {
        io::Error::new(error.kind(), format!("locking worktree state: {error}"))
    })?;
    let before = store.read()?;
    let status = options.command.status()?;
    let outcome = if status.success() {
        Outcome::Pass
    } else {
        Outcome::Fail
    };
    let (next, action) = step(before, outcome);
    let checkpoint = if action == Action::Commit && !options.dry_run {
        repository.commit(&options.message)
    } else {
        Ok(false)
    };
    let after = if checkpoint.is_ok() { next } else { before };
    store.write(after)?;
    let sha = if log.is_some() && matches!(checkpoint, Ok(true)) {
        repository.head().map(Some)
    } else {
        Ok(None)
    };

    if let Some(log) = log {
        Event {
            before,
            after,
            outcome,
            action,
            sha: sha.as_ref().ok().and_then(|sha| sha.as_deref()),
            exit_code: status.code(),
        }
        .append(log)?;
    }
    Ok((outcome, checkpoint.and(sha).map(|_| ())))
}
