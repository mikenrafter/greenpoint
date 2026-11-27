use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_REPOSITORY: AtomicU64 = AtomicU64::new(0);

struct Repo(PathBuf);

impl Repo {
    fn new() -> io::Result<Self> {
        let repo = loop {
            let id = NEXT_REPOSITORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("greenpoint-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => break Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error),
            }
        };
        repo.git(["init", "-q"])?;
        repo.git(["config", "user.name", "t"])?;
        repo.git(["config", "user.email", "t@t"])?;
        repo.git(["commit", "--allow-empty", "-qm", "initial"])?;
        Ok(repo)
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        command
    }

    fn git<const N: usize>(&self, args: [&str; N]) -> io::Result<String> {
        let output = self.command("git").args(args).output()?;
        if output.status.success() {
            String::from_utf8(output.stdout).map_err(io::Error::other)
        } else {
            Err(io::Error::other(format!(
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )))
        }
    }

    fn run(&self, flags: &[&str], command: &str, code: i32) -> io::Result<Output> {
        let output = self
            .command(env!("CARGO_BIN_EXE_greenpoint"))
            .arg("run")
            .args(flags)
            .args(["--", "sh", "-c", command])
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }

    fn write(&self, path: &str, contents: &str) -> io::Result<()> {
        let path = self.0.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, contents)
    }

    fn read(&self, path: &str) -> io::Result<String> {
        fs::read_to_string(self.0.join(path))
    }

    fn state(&self) -> io::Result<String> {
        self.read(".git/greenpoint/state")
    }

    fn seed(&self, paths: &[&str]) -> io::Result<()> {
        for path in paths {
            self.write(path, "original\n")?;
            self.git(["add", "--", path])?;
        }
        self.git(["commit", "-qm", "seed"])?;
        Ok(())
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const OWNED: &[&str] = &["--path", "owned", "--log", "events.jsonl"];

// why: a checkpoint must preserve unrelated staged and unstaged work.
// proves: CLAIM(owned-paths)
// catches: committing every staged file, globbing an owned scope, dropping owned untracked files or already-staged deletes.
#[test]
fn commits_only_owned_changes() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.seed(&["owned/edit", "owned/remove", "other-staged", "other-dirty"])?;
    repo.write("owned/.gitignore", "ignored\n")?;
    repo.write("owned/edit", "changed\n")?;
    repo.write("owned/new", "untracked\n")?;
    repo.write("owned/ignored", "ignored\n")?;
    repo.write("other-staged", "staged\n")?;
    repo.write("other-dirty", "dirty\n")?;
    repo.git(["rm", "--", "owned/remove"])?;
    repo.git(["add", "--", "other-staged"])?;
    let unstaged = repo.git(["diff", "--name-only", "--", "other-dirty"])?;
    assert_eq!(unstaged, "other-dirty\n");

    repo.run(OWNED, "exit 4", 1)?;
    repo.run(
        &[
            "--path",
            "owned",
            "--path",
            "absent",
            "--message",
            "slice passes",
            "--trailer",
            "Test-Phase: green",
            "--trailer",
            "Co-Authored-By: teammate <t2@t>",
            "--log",
            "events.jsonl",
        ],
        "exit 0",
        0,
    )?;

    assert_eq!(
        repo.git(["diff-tree", "--no-commit-id", "--name-status", "-r", "HEAD"])?,
        "A\towned/.gitignore\nM\towned/edit\nA\towned/new\nD\towned/remove\n"
    );
    assert_eq!(
        repo.git(["diff", "--cached", "--name-only"])?,
        "other-staged\n"
    );
    assert_eq!(repo.git(["diff", "--name-only"])?, "other-dirty\n");
    assert_eq!(
        repo.git(["show", "-s", "--format=%B", "HEAD"])?.trim_end(),
        "slice passes\n\nTest-Phase: green\nCo-Authored-By: teammate <t2@t>"
    );
    Ok(())
}

// why: path names containing Git pathspec metacharacters are valid owned paths.
// proves: CLAIM(owned-paths)
// catches: passing an owned wildcard as Git syntax or allowing the whole repository as a scope.
#[test]
fn owns_literal_paths() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("a*.rs", "mine\n")?;
    repo.write("abc.rs", "theirs\n")?;
    repo.run(&["--path", "./"], "exit 0", 2)?;
    repo.run(&["--path", "a*.rs"], "exit 1", 1)?;
    repo.run(&["--path", "a*.rs"], "exit 0", 0)?;
    assert_eq!(repo.git(["ls-tree", "--name-only", "HEAD"])?, "a*.rs\n");
    assert_eq!(
        repo.git(["ls-files", "--others", "--exclude-standard"])?,
        "abc.rs\n"
    );
    Ok(())
}

// why: the persisted failing state schedules another attempt after a hook rejects the commit.
// catches: advancing state on a rejected commit or resetting failing state when a process starts.
#[test]
fn failed_commit_retries_after_restart() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("owned/file", "fix\n")?;
    let hook = ".git/hooks/pre-commit";
    repo.write(hook, "#!/bin/sh\nexit 1\n")?;
    fs::set_permissions(repo.0.join(hook), fs::Permissions::from_mode(0o755))?;
    let original_head = repo.git(["rev-parse", "HEAD"])?;

    repo.run(OWNED, "exit 7", 1)?;
    assert_eq!(repo.state()?, "failing\n");
    repo.run(OWNED, "exit 0", 2)?;
    assert_eq!(repo.state()?, "failing\n");
    assert_eq!(repo.git(["rev-parse", "HEAD"])?, original_head);

    fs::remove_file(repo.0.join(hook))?;
    repo.run(OWNED, "exit 0", 0)?;
    assert_eq!(repo.state()?, "passing\n");
    assert_eq!(repo.git(["show", "HEAD:owned/file"])?, "fix\n");
    assert_eq!(
        repo.git(["show", "-s", "--format=%s", "HEAD"])?,
        "greenpoint: tests pass\n"
    );

    let head = repo.git(["rev-parse", "HEAD"])?;
    let log = repo.read("events.jsonl")?;
    let [failure, rejected_commit, successful_commit] = log
        .lines()
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|lines: Vec<_>| {
            io::Error::other(format!("expected 3 events, got {}", lines.len()))
        })?;
    assert!(failure.ends_with(r#""state_before":"unknown","state_after":"failing","outcome":"fail","action":"log","sha":null,"exit_code":7}"#));
    assert!(rejected_commit.ends_with(r#""state_before":"failing","state_after":"failing","outcome":"pass","action":"commit","sha":null,"exit_code":0}"#));
    assert!(successful_commit.ends_with(&format!(r#""state_before":"failing","state_after":"passing","outcome":"pass","action":"commit","sha":"{}","exit_code":0}}"#, head.trim())));
    Ok(())
}

// why: an unreadable state value cannot claim a passing baseline or a pending checkpoint.
// catches: reading invalid bytes as passing or treating a nonempty state file as failing.
#[test]
fn corrupt_state_baselines_without_commit() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("owned/new", "ready\n")?;
    let state = repo.0.join(".git/greenpoint/state");
    fs::create_dir_all(repo.0.join(".git/greenpoint"))?;
    fs::write(state, b"failing\n\xff")?;
    let head = repo.git(["rev-parse", "HEAD"])?;

    repo.run(OWNED, "exit 0", 0)?;
    assert_eq!(repo.state()?, "passing\n");
    assert_eq!(repo.git(["rev-parse", "HEAD"])?, head);
    assert!(
        repo.read("events.jsonl")?
            .contains(r#""state_before":"unknown","state_after":"passing","outcome":"pass","action":"none","sha":null,"exit_code":0"#)
    );
    Ok(())
}

// why: a passing run still clears the pending checkpoint when its paths are clean or its commit is simulated.
// catches: staging unrelated dirt on a no-change run or running git add in dry-run mode.
#[test]
fn skips_clean_and_simulated_commits() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.seed(&["owned/file", "other"])?;
    repo.write("other", "dirty\n")?;
    let head = repo.git(["rev-parse", "HEAD"])?;
    repo.run(OWNED, "exit 1", 1)?;
    repo.run(OWNED, "exit 0", 0)?;
    assert_eq!(repo.state()?, "passing\n");
    assert_eq!(repo.git(["diff", "--name-only"])?, "other\n");

    repo.write("owned/file", "fix\n")?;
    repo.run(&["--dry-run"], "exit 1", 1)?;
    repo.run(&["--dry-run", "--path", "owned"], "exit 0", 0)?;
    assert_eq!(repo.state()?, "passing\n");
    assert_eq!(repo.git(["diff", "--cached", "--name-only"])?, "");
    assert_eq!(repo.git(["diff", "--name-only"])?, "other\nowned/file\n");
    assert_eq!(repo.git(["rev-parse", "HEAD"])?, head);
    Ok(())
}

// why: linked worktrees have independent checkpoint histories even though their Git objects are shared.
// catches: storing failure in the Git common directory and committing a different worktree's first pass.
#[test]
fn isolates_linked_worktree_state() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.git(["worktree", "add", "--detach", "linked", "HEAD"])?;
    repo.run(OWNED, "exit 1", 1)?;
    let output = repo
        .command(env!("CARGO_BIN_EXE_greenpoint"))
        .current_dir(repo.0.join("linked"))
        .args([
            "run",
            "--path",
            "owned",
            "--",
            "sh",
            "-c",
            "mkdir -p owned && touch owned/new",
        ])
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(repo.state()?, "failing\n");
    assert_eq!(
        repo.read(".git/worktrees/linked/greenpoint/state")?,
        "passing\n"
    );
    assert_eq!(
        repo.git(["-C", "linked", "status", "--short"])?,
        "?? owned/\n"
    );
    Ok(())
}

// why: the lock keeps a second process from stepping from the same persisted state concurrently.
// proves: CLAIM(serial-steps)
// catches: locking the replaceable state file itself or omitting locking.
#[test]
fn busy_worktree() -> io::Result<()> {
    let repo = Repo::new()?;
    let directory = repo.0.join(".git/greenpoint");
    fs::create_dir_all(&directory)?;
    let lock = File::open(directory)?;
    lock.try_lock()?;
    repo.run(&["--dry-run"], "touch ran", 2)?;
    assert!(!Path::is_file(&repo.0.join("ran")));
    drop(lock);
    repo.run(&["--dry-run"], "touch ran", 0)?;
    assert!(Path::is_file(&repo.0.join("ran")));
    assert_eq!(repo.state()?, "passing\n");
    Ok(())
}

// why: output passthrough is the CLI default, and quiet affects only the child's streams.
// catches: always silencing the child, forwarding only one stream, or leaking quiet output.
#[test]
fn quiet_controls_child_output() -> io::Result<()> {
    let repo = Repo::new()?;
    let command = "printf standard; printf diagnostic >&2; exit 14";
    let loud = repo.run(&["--dry-run"], command, 1)?;
    assert_eq!(loud.stdout, b"standard");
    assert_eq!(loud.stderr, b"diagnostic");
    let quiet = repo.run(&["--dry-run", "--quiet"], command, 1)?;
    assert_eq!(quiet.stdout, b"");
    assert_eq!(quiet.stderr, b"");
    Ok(())
}
