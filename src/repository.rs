use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;

pub struct Repository {
    git_dir: PathBuf,
    common_dir: PathBuf,
    root: PathBuf,
    paths: BTreeSet<PathBuf>,
}

impl Repository {
    pub fn open(paths: &[PathBuf]) -> io::Result<Self> {
        let mut repository = Self {
            git_dir: fs::canonicalize(git_path(&["rev-parse", "--absolute-git-dir"])?)?,
            common_dir: fs::canonicalize(git_path(&["rev-parse", "--git-common-dir"])?)?,
            root: fs::canonicalize(git_path(&["rev-parse", "--show-toplevel"])?)?,
            paths: BTreeSet::new(),
        };
        let directory = std::env::current_dir()?;
        repository.paths = paths
            .iter()
            .map(|path| repository.owned_path(path, &directory))
            .collect::<io::Result<_>>()?;
        Ok(repository)
    }

    pub fn state_directory(&self, slice: Option<&OsStr>) -> io::Result<PathBuf> {
        let (namespace, input) = slice.map_or_else(
            || {
                let mut input = Vec::new();
                for path in &self.paths {
                    input.extend_from_slice(path.as_os_str().as_bytes());
                    input.push(0);
                }
                ("paths", input)
            },
            |name| ("named", name.as_bytes().to_vec()),
        );
        let output = with_input(self.git().args(["hash-object", "--stdin"]), &input)?;
        if !output.status.success() {
            return Err(git_error("hash-object", &output));
        }
        let hash = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
        let hash = hash.trim_end();
        if !is_object_id(hash) {
            return Err(io::Error::other(
                "git hash-object returned an invalid slice hash",
            ));
        }
        Ok(self
            .git_dir
            .join("greenpoint")
            .join(format!("{namespace}-{hash}")))
    }

    pub fn log_path(&self, path: &Path) -> io::Result<PathBuf> {
        let resolved = match fs::canonicalize(path) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if fs::symlink_metadata(path).is_ok() {
                    return Err(error);
                }
                let name = path.file_name().ok_or(error)?;
                let parent = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty());
                fs::canonicalize(parent.unwrap_or_else(|| Path::new(".")))?.join(name)
            }
            Err(error) => return Err(error),
        };
        let requested = normalize(&std::env::current_dir()?.join(path));
        if [&requested, &resolved].iter().any(|path| {
            path.strip_prefix(&self.root)
                .is_ok_and(|relative| self.owns(relative))
        }) {
            return Err(invalid_path("--log cannot be inside an owned path", path));
        }
        Ok(resolved)
    }

    pub fn is_metadata(&self, path: &Path) -> bool {
        path.starts_with(&self.git_dir) || path.starts_with(&self.common_dir)
    }

    pub fn ignored_paths<'a>(
        &self,
        paths: impl Iterator<Item = &'a PathBuf>,
    ) -> io::Result<BTreeSet<PathBuf>> {
        let mut input = Vec::new();
        for path in paths {
            if let Ok(relative) = path.strip_prefix(&self.root) {
                input.extend_from_slice(b"./");
                input.extend_from_slice(relative.as_os_str().as_bytes());
                input.push(0);
            }
        }
        if input.is_empty() {
            return Ok(BTreeSet::new());
        }
        let output = with_input(
            Command::new("git")
                .current_dir(&self.root)
                .env("GIT_LITERAL_PATHSPECS", "0")
                .args(["check-ignore", "--no-index", "-z", "--stdin"]),
            &input,
        )?;
        match output.status.code() {
            Some(0) => (),
            Some(1) => return Ok(BTreeSet::new()),
            _ => return Err(git_error("check-ignore", &output)),
        }
        let mut ignored: BTreeSet<_> = nul_fields(&output.stdout)
            .map(|path| {
                self.root
                    .join(OsStr::from_bytes(path.strip_prefix(b"./").unwrap_or(path)))
            })
            .collect();
        // --no-index lets Git accept paths inside submodules. Keep tracked
        // files eligible for watch even if they now match an ignore rule.
        let tracked = checked(
            "ls-files",
            self.git().args([
                "ls-files",
                "--cached",
                "--ignored",
                "--exclude-standard",
                "-z",
            ]),
        )?;
        for path in nul_fields(&tracked.stdout) {
            ignored.remove(&self.root.join(OsStr::from_bytes(path)));
        }
        Ok(ignored)
    }

    // CLAIM(owned-paths): both index and commit operations receive literal paths selected
    // from the owned scopes [commits_only_owned_changes and owns_literal_paths tests].
    pub fn commit(&self, message: &str) -> io::Result<Option<String>> {
        let mut changed = if self.has_head()? {
            self.tracked_changes(Some("HEAD"))?
        } else {
            self.tracked_changes(Some("--cached"))?
        };

        let mut stage = self.paths_changed(
            "ls-files",
            self.git()
                .args(["ls-files", "-z", "--others", "--exclude-standard"]),
        )?;
        changed.extend(stage.iter().cloned());
        if changed.is_empty() {
            return Ok(None);
        }

        let staged_before = self.unowned_index_changes()?;
        // The index can already contain a deletion. Such paths still belong in the
        // commit, but git add cannot match them [commits_only_owned_changes test].
        stage.extend(self.tracked_changes(None)?);
        // ↳ CLAIM(owned-paths)
        let mut add = stage.intersection(&changed).peekable();
        if add.peek().is_some() {
            checked("add", self.git().args(["add", "--"]).args(add))?;
        }
        let committed = checked(
            "commit",
            self.git()
                .env("LC_ALL", "C")
                .args(["-c", "core.abbrev=no", "-c", "color.ui=false"])
                .args(["commit", "--no-quiet", "--only", "-m", message, "--"])
                .args(changed),
        )?;
        let sha = commit_summary_id(&committed.stdout)?;
        self.verify_commit(&sha, &staged_before).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("commit {sha} failed verification. {error}. Inspect the commit and index and decide whether to reset or amend."),
            )
        })?;
        Ok(Some(sha))
    }

    fn verify_commit(
        &self,
        sha: &str,
        staged_before: &BTreeMap<OsString, Vec<u8>>,
    ) -> io::Result<()> {
        let commit = checked(
            "diff-tree",
            self.git().args([
                "diff-tree",
                "--root",
                "--no-commit-id",
                "--name-only",
                "--ignore-submodules=none",
                "--no-renames",
                "-r",
                "-z",
                sha,
            ]),
        )?;
        let stray_commit: Vec<_> = nul_fields(&commit.stdout)
            .map(OsStr::from_bytes)
            .filter(|path| !self.owns(Path::new(path)))
            .collect();
        let staged_after = self.unowned_index_changes()?;
        let stray_index: Vec<_> = staged_after
            .iter()
            .filter(|(path, change)| staged_before.get(*path) != Some(*change))
            .map(|(path, _)| path)
            .collect();
        if stray_commit.is_empty() && stray_index.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "unowned paths in commit: {stray_commit:?}; newly staged unowned paths: {stray_index:?}"
            )))
        }
    }

    fn unowned_index_changes(&self) -> io::Result<BTreeMap<OsString, Vec<u8>>> {
        let output = checked(
            "diff",
            self.git().args([
                "diff",
                "--cached",
                "--raw",
                "--ignore-submodules=none",
                "--no-ext-diff",
                "-z",
                "--no-renames",
                "--no-abbrev",
                "--",
            ]),
        )?;
        let mut fields = nul_fields(&output.stdout);
        let mut changes = BTreeMap::new();
        while let Some(change) = fields.next() {
            let path = fields
                .next()
                .map(OsStr::from_bytes)
                .ok_or_else(|| io::Error::other("git diff returned an incomplete index entry"))?;
            if !self.owns(Path::new(path)) {
                changes.insert(path.to_owned(), change.to_vec());
            }
        }
        Ok(changes)
    }

    fn owns(&self, path: &Path) -> bool {
        self.paths.iter().any(|owned| path.starts_with(owned))
    }

    fn owned_path(&self, path: &Path, directory: &Path) -> io::Result<PathBuf> {
        let absolute = normalize(&directory.join(path));
        let relative = absolute
            .strip_prefix(&self.root)
            .ok()
            .filter(|relative| !relative.as_os_str().is_empty())
            .ok_or_else(|| invalid_path("--path must be below the repository root", path))?;
        if relative.starts_with(".git")
            || self.is_metadata(&absolute)
            || self.git_dir.starts_with(&absolute)
            || self.common_dir.starts_with(&absolute)
        {
            return Err(invalid_path(
                "--path cannot be inside the Git directory",
                path,
            ));
        }
        for parent in relative.ancestors().skip(1) {
            if metadata(&self.root.join(parent))?.is_some_and(|entry| entry.is_symlink()) {
                return Err(invalid_path(
                    "--path cannot descend through a symlink",
                    path,
                ));
            }
        }
        if metadata(&absolute)?.is_some() || self.path_is_tracked(relative)? {
            Ok(relative.to_owned())
        } else {
            Err(invalid_path(
                "--path matches nothing in the worktree, index or HEAD",
                path,
            ))
        }
    }

    fn path_is_tracked(&self, path: &Path) -> io::Result<bool> {
        let in_index = checked(
            "ls-files",
            self.git()
                .args(["ls-files", "--cached", "-z", "--"])
                .arg(path),
        )?;
        if !in_index.stdout.is_empty() {
            return Ok(true);
        }
        if !self.has_head()? {
            return Ok(false);
        }
        let in_head = checked(
            "ls-tree",
            self.git()
                .args(["ls-tree", "-r", "-z", "HEAD", "--"])
                .arg(path),
        )?;
        Ok(!in_head.stdout.is_empty())
    }

    fn has_head(&self) -> io::Result<bool> {
        let head = self
            .git()
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .output()?;
        match head.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(git_error("rev-parse", &head)),
        }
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
        Ok(nul_fields(&output.stdout)
            .map(|path| OsStr::from_bytes(path).to_owned())
            .collect())
    }
}

fn commit_summary_id(stdout: &[u8]) -> io::Result<String> {
    for line in stdout.rsplit(|byte| *byte == b'\n') {
        let Some(line) = line.strip_prefix(b"[") else {
            continue;
        };
        let mut words = line.split(|byte| *byte == b' ');
        words.next();
        let mut id = words.next();
        if id == Some(b"(root-commit)") {
            id = words.next();
        }
        if let Some(id) = id
            .and_then(|id| id.strip_suffix(b"]"))
            .and_then(|id| std::str::from_utf8(id).ok())
            .filter(|id| is_object_id(id))
        {
            return Ok(id.to_owned());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "git commit succeeded without a readable commit ID. Inspect the commit and index.",
    ))
}

fn is_object_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn nul_fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
}

fn normalize(path: &Path) -> PathBuf {
    let mut absolute = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            absolute.pop();
        } else {
            absolute.push(component);
        }
    }
    absolute
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn invalid_path(message: &str, path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{message}: {}", path.display()),
    )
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

fn with_input(command: &mut Command, input: &[u8]) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing git stdin pipe"))?;
    thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output()?;
        let written = writer
            .join()
            .map_err(|_| io::Error::other("writing git stdin failed"))?;
        if output.status.success() {
            written?;
        }
        Ok(output)
    })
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
