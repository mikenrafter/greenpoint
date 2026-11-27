use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use crate::state::Store;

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

    pub fn is_ignored_directory(&self, path: &Path) -> io::Result<bool> {
        Ok(!self.ignored_paths(std::iter::once(path))?.is_empty())
    }

    pub fn ignored_paths<'a>(
        &self,
        paths: impl Iterator<Item = &'a Path>,
    ) -> io::Result<BTreeSet<PathBuf>> {
        let mut input = Vec::new();
        for path in paths {
            if let Ok(relative) = path.strip_prefix(&self.root)
                && !relative.as_os_str().is_empty()
            {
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
        Ok(nul_fields(&output.stdout)
            .map(|path| {
                self.root
                    .join(OsStr::from_bytes(path.strip_prefix(b"./").unwrap_or(path)))
            })
            .collect())
    }

    pub fn ignored_tracked_paths(&self, root: &Path) -> io::Result<Vec<PathBuf>> {
        let scope = if self.root.starts_with(root) {
            Path::new(".")
        } else if let Ok(scope) = root.strip_prefix(&self.root) {
            scope
        } else {
            return Ok(Vec::new());
        };
        let tracked = checked(
            "ls-files",
            self.git()
                .args([
                    "ls-files",
                    "--cached",
                    "--ignored",
                    "--exclude-standard",
                    "-z",
                    "--",
                ])
                .arg(scope),
        )?;
        Ok(nul_fields(&tracked.stdout)
            .map(|path| self.root.join(OsStr::from_bytes(path)))
            .collect())
    }

    // CLAIM(owned-paths): checkpoints contain only the selected literal paths
    // [commits_only_owned_changes and owns_literal_paths tests].
    pub fn commit(
        &self,
        message: &str,
        allow_hooks: bool,
        timeout: Duration,
    ) -> io::Result<Option<String>> {
        let directory = self.git_dir.join("greenpoint");
        let _lock = Store::lock(&directory, timeout).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("locking worktree checkpoint: {error}"),
            )
        })?;
        let parent = self.head()?;
        if allow_hooks {
            self.commit_with_hooks(message, parent.as_deref())
        } else {
            self.commit_without_hooks(message, parent.as_deref(), &directory)
        }
    }

    fn commit_without_hooks(
        &self,
        message: &str,
        parent: Option<&str>,
        directory: &Path,
    ) -> io::Result<Option<String>> {
        let index = directory.join("checkpoint-index");
        remove_if_present(&index)?;
        remove_if_present(&directory.join("checkpoint-index.lock"))?;
        let private_index = RemoveFile(index);
        let git = || self.plumbing_index(&private_index.0);
        let mut seed = git();
        seed.arg("read-tree").arg(parent.unwrap_or("--empty"));
        checked("read-tree", &mut seed)?;

        // Use the real index to discover worktree changes so skip-worktree
        // entries stay excluded and force-added ignored files stay eligible.
        let mut changed = self.tracked_changes(self.git(), Some(parent.unwrap_or("--cached")))?;
        changed.extend(self.untracked_paths(self.git())?);
        if changed.is_empty() {
            return Ok(None);
        }

        let mut add = Vec::new();
        let mut force = Vec::new();
        for path in &changed {
            match metadata(&self.root.join(path))? {
                Some(entry) if entry.is_file() || entry.is_symlink() => force.push(path),
                Some(_) => add.push(path),
                None if parent.is_some() => add.push(path),
                None => (),
            }
        }
        // ↳ CLAIM(owned-paths)
        if !add.is_empty() {
            checked("add", git().args(["add", "-A", "--"]).args(add))?;
        }
        // Force only individual files selected by Git. A directory pathspec
        // could otherwise add ignored files that never appeared in the diff.
        if !force.is_empty() {
            checked("add", git().args(["add", "-A", "-f", "--"]).args(force))?;
        }
        let staged = git()
            .args([
                "diff",
                "--cached",
                "--quiet",
                "--no-ext-diff",
                "--ignore-submodules=none",
            ])
            .args(parent)
            .output()?;
        match staged.status.code() {
            Some(0) => return Ok(None),
            Some(1) => (),
            _ => return Err(git_error("diff", &staged)),
        }

        let tree = checked("write-tree", git().arg("write-tree"))?;
        let tree = object_id(&tree.stdout)?;
        let mut commit = git();
        commit.args(["commit-tree", tree, "-m", message]);
        if let Some(parent) = parent {
            commit.args(["-p", parent]);
        }
        let committed = checked("commit-tree", &mut commit)?;
        let sha = object_id(&committed.stdout)?;
        let stray_commit = self.unowned_commit_paths(sha)?;
        if !stray_commit.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("checkpoint would change unowned paths: {stray_commit:?}"),
            ));
        }

        self.publish_checkpoint(sha, parent)?;
        Ok(Some(sha.to_owned()))
    }

    fn publish_checkpoint(&self, sha: &str, parent: Option<&str>) -> io::Result<()> {
        let index = git_path_at(self.git().args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index",
        ]))?;
        let mut lock_path = index.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("locking {}: {error}", lock_path.display()),
                )
            })?;
        let index_lock = RemoveFile(lock_path);
        match fs::copy(&index, &index_lock.0) {
            Ok(_) => (),
            // A fresh repository has no index yet; Git rejects the empty lock file
            // as an index, so write a valid empty one into it (the lock stays held).
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                checked(
                    "read-tree",
                    self.plumbing_index(&index_lock.0)
                        .args(["read-tree", "--empty"]),
                )?;
            }
            Err(error) => return Err(error),
        }
        let before = self.unowned_index_entries(self.git())?;
        // Prepare the scoped reset before publishing HEAD. Git's index.lock
        // keeps other index writers out until the prepared index is installed.
        checked(
            "reset",
            self.plumbing_index(&index_lock.0)
                .args(["reset", "-q", "--no-refresh", sha, "--"])
                .args(&self.paths),
        )?;
        let after = self.unowned_index_entries(self.plumbing_index(&index_lock.0))?;
        let stray_index = changed_index_paths(&before, &after);
        if !stray_index.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("checkpoint would change unowned index paths: {stray_index:?}"),
            ));
        }
        checked(
            "update-ref",
            self.plumbing().args([
                "update-ref",
                "-m",
                "greenpoint checkpoint",
                "HEAD",
                sha,
                parent.unwrap_or(""),
            ]),
        )?;
        index_lock.install(&index).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("commit {sha} landed but Git's index could not be updated: {error}. Inspect the commit and index."),
            )
        })?;
        Ok(())
    }

    fn commit_with_hooks(&self, message: &str, parent: Option<&str>) -> io::Result<Option<String>> {
        let mut changed = self.tracked_changes(self.git(), Some(parent.unwrap_or("--cached")))?;
        let mut stage = self.untracked_paths(self.git())?;
        changed.extend(stage.iter().cloned());
        if changed.is_empty() {
            return Ok(None);
        }

        let empty_tree = with_input(
            self.git().args(["hash-object", "-t", "tree", "--stdin"]),
            b"",
        )?;
        if !empty_tree.status.success() {
            return Err(git_error("hash-object", &empty_tree));
        }
        let empty_tree = object_id(&empty_tree.stdout)?;
        let staged_before = self.hook_index_entries(empty_tree)?;
        // The index can already contain a deletion. Such paths still belong in the
        // commit, but git add cannot match them [commits_only_owned_changes test].
        stage.extend(self.tracked_changes(self.git(), None)?);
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
        self.verify_commit(&sha, &staged_before, empty_tree).map_err(|error| {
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
        staged_before: &IndexEntries,
        empty_tree: &str,
    ) -> io::Result<()> {
        let stray_commit = self.unowned_commit_paths(sha)?;
        let staged_after = self.hook_index_entries(empty_tree)?;
        let stray_index = changed_index_paths(staged_before, &staged_after);
        if stray_commit.is_empty() && stray_index.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "unowned paths in commit: {stray_commit:?}; changed unowned index paths: {stray_index:?}"
            )))
        }
    }

    fn unowned_commit_paths(&self, sha: &str) -> io::Result<Vec<OsString>> {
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
        Ok(nul_fields(&commit.stdout)
            .map(OsStr::from_bytes)
            .filter(|path| !self.owns(Path::new(path)))
            .map(OsStr::to_owned)
            .collect())
    }

    fn unowned_index_entries(&self, mut git: Command) -> io::Result<IndexEntries> {
        let output = checked("ls-files", git.args(["ls-files", "--stage", "-v", "-z"]))?;
        let mut entries = IndexEntries::new();
        for entry in nul_fields(&output.stdout) {
            let (info, path) = split_field(entry, b'\t').ok_or_else(|| {
                io::Error::other("git ls-files returned an incomplete index entry")
            })?;
            let path = OsStr::from_bytes(path);
            if !self.owns(Path::new(path)) {
                entries
                    .entry(path.to_owned())
                    .or_default()
                    .stages
                    .push(info.to_vec());
            }
        }
        Ok(entries)
    }

    fn hook_index_entries(&self, empty_tree: &str) -> io::Result<IndexEntries> {
        let mut entries = self.unowned_index_entries(self.git())?;
        // An intent-to-add entry has the same mode and object as a staged empty
        // file. Only the latter appears in a staged diff against an empty tree.
        let staged = checked(
            "diff",
            self.git().args([
                "diff",
                "--cached",
                "--ita-invisible-in-index",
                "--diff-filter=A",
                "--name-only",
                "--no-ext-diff",
                "--no-renames",
                "--ignore-submodules=none",
                "-z",
                empty_tree,
            ]),
        )?;
        for path in nul_fields(&staged.stdout) {
            if let Some(entry) = entries.get_mut(OsStr::from_bytes(path)) {
                entry.staged = true;
            }
        }
        Ok(entries)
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
        if self.is_inside_submodule(relative)? {
            return Err(invalid_path("--path cannot descend into a submodule", path));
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

    fn is_inside_submodule(&self, path: &Path) -> io::Result<bool> {
        let ancestors: Vec<_> = path
            .ancestors()
            .skip(1)
            .filter(|parent| !parent.as_os_str().is_empty())
            .collect();
        if ancestors.is_empty() {
            return Ok(false);
        }
        let is_ancestor_gitlink = |output: Output| {
            nul_fields(&output.stdout).any(|entry| {
                entry.starts_with(b"160000 ")
                    && split_field(entry, b'\t').is_some_and(|(_, name)| {
                        ancestors.contains(&Path::new(OsStr::from_bytes(name)))
                    })
            })
        };
        let index = checked(
            "ls-files",
            self.git()
                .args(["ls-files", "--stage", "-z", "--"])
                .args(&ancestors),
        )?;
        if is_ancestor_gitlink(index) {
            return Ok(true);
        }
        let Some(head) = self.head()? else {
            return Ok(false);
        };
        let tree = checked(
            "ls-tree",
            self.git()
                .args(["ls-tree", "-r", "-z", &head, "--"])
                .args(&ancestors),
        )?;
        Ok(is_ancestor_gitlink(tree))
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
        let Some(head) = self.head()? else {
            return Ok(false);
        };
        let in_head = checked(
            "ls-tree",
            self.git()
                .args(["ls-tree", "-r", "-z", &head, "--"])
                .arg(path),
        )?;
        Ok(!in_head.stdout.is_empty())
    }

    fn head(&self) -> io::Result<Option<String>> {
        let head = self
            .git()
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .output()?;
        match head.status.code() {
            Some(0) => Ok(Some(object_id(&head.stdout)?.to_owned())),
            Some(1) => Ok(None),
            _ => Err(git_error("rev-parse", &head)),
        }
    }

    fn git(&self) -> Command {
        let mut git = Command::new("git");
        git.arg("--literal-pathspecs").current_dir(&self.root);
        git
    }

    fn plumbing(&self) -> Command {
        let mut git = self.git();
        git.args(["-c", "core.hooksPath=/dev/null"]);
        git
    }

    fn plumbing_index(&self, index: &Path) -> Command {
        let mut git = self.plumbing();
        git.env("GIT_INDEX_FILE", index);
        git
    }

    fn untracked_paths(&self, mut git: Command) -> io::Result<BTreeSet<OsString>> {
        self.paths_changed(
            "ls-files",
            git.args(["ls-files", "-z", "--others", "--exclude-standard"]),
        )
    }

    fn tracked_changes(
        &self,
        mut git: Command,
        compare: Option<&str>,
    ) -> io::Result<BTreeSet<OsString>> {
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
        let line = line
            .strip_prefix(b"detached HEAD ")
            .unwrap_or_else(|| split_field(line, b' ').map_or(line, |(_, rest)| rest));
        let mut words = line.split(|byte| *byte == b' ');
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

#[derive(Default, PartialEq, Eq)]
struct IndexEntry {
    stages: Vec<Vec<u8>>,
    staged: bool,
}

type IndexEntries = BTreeMap<OsString, IndexEntry>;

fn changed_index_paths<'a>(
    before: &'a IndexEntries,
    after: &'a IndexEntries,
) -> BTreeSet<&'a OsString> {
    before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect()
}

struct RemoveFile(PathBuf);

impl RemoveFile {
    fn install(mut self, destination: &Path) -> io::Result<()> {
        fs::rename(&self.0, destination)?;
        self.0.clear();
        Ok(())
    }
}

impl Drop for RemoveFile {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn object_id(output: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(output)
        .ok()
        .map(str::trim_end)
        .filter(|id| is_object_id(id))
        .ok_or_else(|| io::Error::other("git did not return an object ID"))
}

fn is_object_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn split_field(bytes: &[u8], separator: u8) -> Option<(&[u8], &[u8])> {
    let mut fields = bytes.splitn(2, |byte| *byte == separator);
    Some((fields.next()?, fields.next()?))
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
    git_path_at(Command::new("git").args(args))
}

fn git_path_at(command: &mut Command) -> io::Result<PathBuf> {
    let output = checked("rev-parse", command)?;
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
