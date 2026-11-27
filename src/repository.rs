use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

pub struct Repository {
    pub git_dir: PathBuf,
    root: PathBuf,
    paths: Vec<PathBuf>,
}

impl Repository {
    pub fn open(paths: &[PathBuf]) -> io::Result<Self> {
        let git_dir = git_path(&["rev-parse", "--absolute-git-dir"])?;
        let root = git_path(&["rev-parse", "--show-toplevel"])?;
        let directory = std::env::current_dir()?;
        let paths = paths
            .iter()
            .map(|path| owned_path(path, &root, &directory))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            git_dir,
            root,
            paths,
        })
    }

    // CLAIM(owned-paths): both index and commit operations receive literal paths selected
    // from the owned scopes [commits_only_owned_changes and owns_literal_paths tests].
    pub fn commit(&self, message: &str) -> io::Result<bool> {
        let head = self
            .git()
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .output()?;
        let mut changed = match head.status.code() {
            Some(0) => self.tracked_changes(Some("HEAD"))?,
            Some(1) => self.tracked_changes(Some("--cached"))?,
            _ => return Err(git_error("rev-parse", &head)),
        };

        let mut stage = self.paths_changed(
            "ls-files",
            self.git()
                .args(["ls-files", "-z", "--others", "--exclude-standard"]),
        )?;
        changed.extend(stage.iter().cloned());
        if changed.is_empty() {
            return Ok(false);
        }

        // The index can already contain a deletion. Such paths still belong in the
        // commit, but git add cannot match them [commits_only_owned_changes test].
        stage.extend(self.tracked_changes(None)?);
        // ↳ CLAIM(owned-paths)
        let mut add = stage.intersection(&changed).peekable();
        if add.peek().is_some() {
            checked("add", self.git().args(["add", "--"]).args(add))?;
        }
        checked(
            "commit",
            self.git()
                .args(["commit", "--only", "-m", message, "--"])
                .args(changed),
        )?;
        Ok(true)
    }

    pub fn head(&self) -> io::Result<String> {
        let head = checked("rev-parse", self.git().args(["rev-parse", "HEAD"]))?;
        let head = String::from_utf8(head.stdout).map_err(io::Error::other)?;
        Ok(head.trim_end().to_owned())
    }

    fn git(&self) -> Command {
        let mut git = Command::new("git");
        git.arg("--literal-pathspecs").current_dir(&self.root);
        git
    }

    fn tracked_changes(&self, compare: Option<&str>) -> io::Result<BTreeSet<OsString>> {
        let mut git = self.git();
        git.args([
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--ignore-submodules=dirty",
        ]);
        git.args(compare);
        self.paths_changed("diff", &mut git)
    }

    fn paths_changed(&self, operation: &str, git: &mut Command) -> io::Result<BTreeSet<OsString>> {
        let output = checked(operation, git.arg("--").args(&self.paths))?;
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| OsStr::from_bytes(path).to_owned())
            .collect())
    }
}

fn owned_path(path: &Path, root: &Path, directory: &Path) -> io::Result<PathBuf> {
    let absolute = directory.join(path);
    let relative = absolute
        .strip_prefix(root)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .filter(|relative| {
            relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        });
    relative.map(Path::to_owned).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--path must name a file or directory below the repository root without '..': {}",
                path.display()
            ),
        )
    })
}

fn git_path(args: &[&str]) -> io::Result<PathBuf> {
    let output = checked("rev-parse", Command::new("git").args(args))?;
    let path = output
        .stdout
        .strip_suffix(b"\n")
        .filter(|path| !path.is_empty())
        .ok_or_else(|| io::Error::other("git rev-parse returned an empty or incomplete path"))?;
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

fn checked(operation: &str, command: &mut Command) -> io::Result<Output> {
    let output = command.output()?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(git_error(operation, &output))
    }
}

fn git_error(operation: &str, output: &Output) -> io::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    io::Error::other(format!(
        "git {operation} failed ({}): {}",
        output.status,
        stderr.trim_end()
    ))
}
