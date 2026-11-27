use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Unknown,
    Passing,
    Failing,
}

impl State {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Passing => "passing",
            Self::Failing => "failing",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
}

impl Outcome {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Commit,
    Log,
}

impl Action {
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Commit => "commit",
            Self::Log => "log",
        }
    }
}

pub const fn step(state: State, outcome: Outcome) -> (State, Action) {
    match (state, outcome) {
        (State::Unknown | State::Passing, Outcome::Pass) => (State::Passing, Action::None),
        (State::Unknown | State::Passing, Outcome::Fail) => (State::Failing, Action::Log),
        (State::Failing, Outcome::Pass) => (State::Passing, Action::Commit),
        (State::Failing, Outcome::Fail) => (State::Failing, Action::None),
    }
}

pub struct Store {
    directory: PathBuf,
    _lock: File,
}

impl Store {
    // CLAIM(serial-steps): each process holds the directory lock through read, Git, and write
    // [busy_worktree test]. The state inode itself changes on every rename.
    pub fn lock(git_dir: &Path) -> io::Result<Self> {
        let directory = git_dir.join("greenpoint");
        fs::create_dir_all(&directory)?;
        let lock = File::open(&directory)?;
        // ↳ CLAIM(serial-steps)
        lock.try_lock()?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    pub fn read(&self) -> io::Result<State> {
        match fs::read(self.directory.join("state")) {
            Ok(bytes) => Ok(match bytes.as_slice() {
                b"passing\n" => State::Passing,
                b"failing\n" => State::Failing,
                _ => State::Unknown,
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(State::Unknown),
            Err(error) => Err(error),
        }
    }

    pub fn write(&self, state: State) -> io::Result<()> {
        let temporary = self.directory.join("state.tmp");
        match fs::remove_file(&temporary) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        writeln!(file, "{}", state.name())?;
        file.sync_all()?;
        fs::rename(temporary, self.directory.join("state"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // why: the state table defines when a passing result may request a commit.
    // catches: commits on the first pass or drops a transition into failing.
    #[test]
    #[expect(clippy::unnecessary_wraps, reason = "Tests share the Result signature")]
    fn all_state_transitions() -> io::Result<()> {
        for (state, outcome, expected) in [
            (
                State::Unknown,
                Outcome::Pass,
                (State::Passing, Action::None),
            ),
            (State::Unknown, Outcome::Fail, (State::Failing, Action::Log)),
            (
                State::Passing,
                Outcome::Pass,
                (State::Passing, Action::None),
            ),
            (State::Passing, Outcome::Fail, (State::Failing, Action::Log)),
            (
                State::Failing,
                Outcome::Pass,
                (State::Passing, Action::Commit),
            ),
            (
                State::Failing,
                Outcome::Fail,
                (State::Failing, Action::None),
            ),
        ] {
            assert_eq!(step(state, outcome), expected, "{state:?} + {outcome:?}");
        }
        Ok(())
    }
}
