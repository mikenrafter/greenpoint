use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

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
        fs::read_to_string(slice_directory(&self.0.join(".git"))?.join("state"))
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

fn slice_directory(git_dir: &Path) -> io::Result<PathBuf> {
    let mut directories = fs::read_dir(git_dir.join("greenpoint"))?;
    let directory = directories
        .next()
        .transpose()?
        .ok_or_else(|| io::Error::other("missing slice directory"))?;
    assert!(directories.next().is_none(), "expected one slice directory");
    Ok(directory.path())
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
    repo.seed(&[
        "owned/edit",
        "owned/remove",
        "owned/staged",
        "absent",
        "other-staged",
        "other-dirty",
    ])?;
    repo.git(["rm", "--", "absent"])?;
    repo.write("owned/.gitignore", "ignored\nforced\n")?;
    repo.write("owned/edit", "changed\n")?;
    repo.write("owned/new", "untracked\n")?;
    repo.write("owned/ignored", "ignored\n")?;
    repo.write("owned/forced", "explicitly staged\n")?;
    repo.git(["add", "-f", "--", "owned/forced"])?;
    repo.write("owned/staged", "index-only edit\n")?;
    repo.git(["add", "--", "owned/staged"])?;
    repo.write("owned/staged", "original\n")?;
    repo.write("other-staged", "staged\n")?;
    repo.write("other-dirty", "dirty\n")?;
    repo.git(["rm", "--", "owned/remove"])?;
    repo.git(["add", "--", "other-staged"])?;
    let unstaged = repo.git(["diff", "--name-only", "--", "other-dirty"])?;
    assert_eq!(unstaged, "other-dirty\n");

    repo.run(&["--path", "owned", "--path", "absent"], "exit 4", 1)?;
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
        "D\tabsent\nA\towned/.gitignore\nM\towned/edit\nA\towned/forced\nA\towned/new\nD\towned/remove\n"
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

    let flags = ["--allow-hooks", "--path", "owned", "--log", "events.jsonl"];
    repo.run(&flags, "exit 7", 1)?;
    assert_eq!(repo.state()?, "failing\n");
    repo.run(&flags, "exit 0", 2)?;
    assert_eq!(repo.state()?, "failing\n");
    assert_eq!(repo.git(["rev-parse", "HEAD"])?, original_head);

    fs::remove_file(repo.0.join(hook))?;
    repo.run(&flags, "exit 0", 0)?;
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
    repo.run(OWNED, "false", 1)?;
    let state = slice_directory(&repo.0.join(".git"))?.join("state");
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
    repo.run(&["--dry-run", "--path", "owned"], "exit 1", 1)?;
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
    repo.write("owned/new", "main\n")?;
    repo.write("linked/owned/new", "linked\n")?;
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
        fs::read_to_string(slice_directory(&repo.0.join(".git/worktrees/linked"))?.join("state"))?,
        "passing\n"
    );
    assert_eq!(
        repo.git(["-C", "linked", "status", "--short"])?,
        "?? owned/\n"
    );
    Ok(())
}

// why: a contending process waits for the slice lock up to its configured timeout.
// proves: CLAIM(serial-steps)
// catches: locking the replaceable file, omitting locking, or giving up immediately.
#[test]
fn busy_slice() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.run(&["--dry-run"], "true", 0)?;
    let lock = File::open(slice_directory(&repo.0.join(".git"))?)?;
    lock.try_lock()?;
    let output = repo.run(&["--dry-run", "--lock-timeout-s", "0"], "touch ran", 2)?;
    assert!(String::from_utf8_lossy(&output.stderr).contains("timed out"));
    assert!(!repo.0.join("ran").exists());

    let mut contender = repo
        .command(env!("CARGO_BIN_EXE_greenpoint"))
        .args([
            "run",
            "--dry-run",
            "--lock-timeout-s",
            "2",
            "--",
            "touch",
            "ran",
        ])
        .spawn()?;
    thread::sleep(Duration::from_millis(150));
    let while_locked = contender.try_wait()?;
    drop(lock);
    assert!(contender.wait()?.success());
    assert!(while_locked.is_none());
    assert!(repo.0.join("ran").is_file());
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

// why: a first pass in another slice must not claim the failing slice's checkpoint.
// catches: using one worktree state or ignoring explicitly named slices.
#[test]
fn isolates_shared_worktree_slices() -> io::Result<()> {
    for named in [false, true] {
        let repo = Repo::new()?;
        repo.write("a/file", "a\n")?;
        repo.write("b/file", "b\n")?;
        let mut a = vec!["--path", "a"];
        let mut b = if named {
            a.clone()
        } else {
            vec!["--path", "b"]
        };
        if named {
            a.extend(["--slice", "../A"]);
            b.extend(["--slice", "../B"]);
        }
        repo.run(&a, "false", 1)?;
        repo.run(&b, "true", 0)?;
        assert_eq!(repo.git(["log", "-1", "--format=%s"])?, "initial\n");
        repo.run(&a, "true", 0)?;
        assert_eq!(
            repo.git(["ls-tree", "-r", "--name-only", "HEAD"])?,
            "a/file\n"
        );
    }
    Ok(())
}

// why: a red result can land while another run tests the same slice.
// proves: CLAIM(serial-steps)
// catches: holding the lock during the child or stepping from the pre-test state.
#[test]
fn rereads_slice_after_concurrent_test() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("a/file", "a\n")?;
    repo.write("b/file", "b\n")?;
    repo.run(&["--path", "a", "--path", "b"], "true", 0)?;
    let output = repo.command(env!("CARGO_BIN_EXE_greenpoint"))
        .env("GREENPOINT", env!("CARGO_BIN_EXE_greenpoint"))
        .args([
            "run", "--path", "b/.", "--path", "./a", "--", "sh", "-c",
            r#"timeout 3 "$GREENPOINT" run --path a --path b -- false; code=$?; test "$code" -eq 1"#,
        ])
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        repo.git(["ls-tree", "-r", "--name-only", "HEAD"])?,
        "a/file\nb/file\n"
    );
    Ok(())
}

// why: hooks can stage unrelated work in the commit index or in the real index.
// catches: trusting git commit's exit code, inspecting only Git's temporary index, or clearing Failing.
#[test]
fn reports_stray_hook_paths_and_retains_failing_state() -> io::Result<()> {
    for (pre_commit, post_commit, expected_tree, expected_index) in [
        ("git add -A", "true", "mine\nother\n", "D\tother\n"),
        ("true", "git add -- other", "mine\n", "A\tother\n"),
        ("git add -- other", "git add -- other", "mine\nother\n", ""),
    ] {
        let repo = Repo::new()?;
        repo.write("mine", "mine\n")?;
        repo.write("other", "other\n")?;
        for (hook, command) in [("pre-commit", pre_commit), ("post-commit", post_commit)] {
            let hook = format!(".git/hooks/{hook}");
            repo.write(&hook, &format!("#!/bin/sh\n{command}\n"))?;
            fs::set_permissions(repo.0.join(hook), fs::Permissions::from_mode(0o755))?;
        }
        let flags = [
            "--allow-hooks",
            "--path",
            "mine",
            "--log",
            ".git/events.jsonl",
        ];
        repo.run(&flags, "false", 1)?;
        let output = repo.run(&flags, "true", 2)?;
        let head = repo.git(["rev-parse", "HEAD"])?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("other"), "{stderr}");
        assert!(stderr.contains(head.trim()), "{stderr}");
        assert!(stderr.contains("reset"), "{stderr}");
        assert_eq!(
            repo.git(["ls-tree", "-r", "--name-only", "HEAD"])?,
            expected_tree
        );
        assert_eq!(
            repo.git(["diff", "--cached", "--name-status"])?,
            expected_index
        );
        assert!(
            repo.read(".git/events.jsonl")?
                .contains(r#""state_before":"failing","state_after":"failing","outcome":"pass""#)
        );
    }
    Ok(())
}

// why: a post-commit hook may advance HEAD before greenpoint can read it.
// catches: logging the SHA of the hook's commit.
#[test]
fn logs_own_commit_when_hook_advances_head() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("owned/file", "mine\n")?;
    let hook = ".git/hooks/post-commit";
    repo.write(
        hook,
        "#!/bin/sh\ngit -c core.hooksPath=/dev/null commit --allow-empty -qm intervening\n",
    )?;
    fs::set_permissions(repo.0.join(hook), fs::Permissions::from_mode(0o755))?;
    let flags = ["--allow-hooks", "--path", "owned", "--log", "events.jsonl"];
    repo.run(&flags, "false", 1)?;
    repo.run(&flags, "true", 0)?;
    assert_eq!(
        repo.git(["log", "-2", "--format=%s"])?,
        "intervening\ngreenpoint: tests pass\n"
    );
    let checkpoint = repo.git(["rev-parse", "HEAD^"])?;
    assert!(
        repo.read("events.jsonl")?
            .contains(&format!(r#""sha":"{}""#, checkpoint.trim()))
    );
    Ok(())
}

// why: a typo or a Git administrative path must fail before the command runs.
// catches: silently accepting an unmatched path, Git metadata, or files reached through directory symlinks.
#[test]
fn rejects_invalid_owned_paths_before_running() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("src/file", "x\n")?;
    std::os::unix::fs::symlink("src", repo.0.join("alias"))?;
    for path in ["scr", ".git", ".git/hooks", "alias/file"] {
        let output = repo.run(&["--path", path], "touch ran", 2)?;
        assert!(String::from_utf8_lossy(&output.stderr).contains(path));
    }
    assert!(!repo.0.join("ran").exists());
    repo.run(&["--path", "src"], "touch ran", 0)?;
    assert!(repo.0.join("ran").is_file());
    Ok(())
}

// why: callers inside a subdirectory can own sibling paths inside the worktree.
// catches: rejecting all .. components or allowing paths that normalize outside the repository.
#[test]
fn normalizes_parent_paths_from_subdirectory() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("a/file", "x\n")?;
    fs::create_dir(repo.0.join("sub"))?;
    for (path, code) in [("../a", 1), ("../../a", 2)] {
        let output = repo
            .command(env!("CARGO_BIN_EXE_greenpoint"))
            .current_dir(repo.0.join("sub"))
            .args(["run", "--path", path, "--", "false"])
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    repo.run(&["--path", "a"], "true", 0)?;
    assert_eq!(repo.git(["show", "HEAD:a/file"])?, "x\n");
    Ok(())
}

// why: logging inside a slice would feed events into its next checkpoint.
// catches: validating after the log is created or ignoring a symlinked parent.
#[test]
fn rejects_log_inside_owned_path() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("owned/file", "x\n")?;
    std::os::unix::fs::symlink("owned", repo.0.join("alias"))?;
    for log in ["owned/events", "alias/events"] {
        repo.run(&["--path", "owned", "--log", log], "touch ran", 2)?;
    }
    assert!(!repo.0.join("owned/events").exists());
    assert!(!repo.0.join("ran").exists());
    repo.run(&["--path", "owned", "--log", "events"], "touch ran", 0)?;
    assert!(repo.0.join("events").is_file());
    assert!(repo.0.join("ran").is_file());
    Ok(())
}

struct WatchProcess(Child);

impl Drop for WatchProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_watch(repo: &Repo, flags: &[&str], command: &str) -> io::Result<WatchProcess> {
    Ok(WatchProcess(
        repo.command(env!("CARGO_BIN_EXE_greenpoint"))
            .args(["watch", "--interval-ms", "25"])
            .args(flags)
            .args(["--", "sh", "-c", command])
            .stderr(Stdio::from(File::create(repo.0.join(".git/watch-errors"))?))
            .spawn()?,
    ))
}

fn wait_for_file(repo: &Repo, path: &str, contains: &str) -> io::Result<()> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        match repo.read(path) {
            Ok(text) if text.contains(contains) => return Ok(()),
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(io::Error::other(format!(
        "waiting for {path} to contain {contains:?}"
    )))
}

// why: a failed git add in watch mode should retry the checkpoint without requiring another edit.
// catches: exiting or waiting for a filesystem change after a transient Git failure.
#[test]
fn watch_retries_failed_git_call_without_an_edit() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("owned/file", "fix\n")?;
    repo.run(OWNED, "false", 1)?;
    repo.write(".git/index.lock", "")?;
    let watch = start_watch(&repo, OWNED, "true")?;
    wait_for_file(&repo, ".git/watch-errors", "index.lock")?;
    assert_eq!(repo.git(["log", "-1", "--format=%s"])?, "initial\n");
    fs::remove_file(repo.0.join(".git/index.lock"))?;
    wait_for_file(&repo, "events.jsonl", r#""state_after":"passing""#)?;
    assert_eq!(repo.git(["show", "HEAD:owned/file"])?, "fix\n");
    drop(watch);
    Ok(())
}

// why: the CLI accepts a leading dot in an extension filter.
// catches: comparing the full option with Path::extension, which omits the dot.
#[test]
fn watch_matches_dotted_extension() -> io::Result<()> {
    let repo = Repo::new()?;
    let watch = start_watch(
        &repo,
        &["--dry-run", "--ext", ".rs"],
        "echo ran >> .git/runs",
    )?;
    wait_for_file(&repo, ".git/runs", "ran\n")?;
    repo.write("new.rs", "source\n")?;
    wait_for_file(&repo, ".git/runs", "ran\nran\n")?;
    drop(watch);
    assert_eq!(repo.read(".git/runs")?, "ran\nran\n");
    Ok(())
}

// why: ignored artifacts, the event log and state writes must not schedule another run.
// catches: retriggering the command on its own output.
#[test]
fn watch_ignores_generated_files_and_its_own_writes() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.seed(&["target/visible"])?;
    repo.write(".gitignore", "cache/\ntarget/\n")?;
    fs::create_dir_all(repo.0.join("cache/unreadable"))?;
    fs::set_permissions(
        repo.0.join("cache/unreadable"),
        fs::Permissions::from_mode(0o000),
    )?;
    let watch = start_watch(
        &repo,
        &["--dry-run", "--log", "events.jsonl"],
        "echo ran >> .git/runs; echo bytecode >> cache/out.pyc",
    )?;
    let ran = wait_for_file(&repo, "events.jsonl", "\"state_after\":\"passing\"");
    fs::set_permissions(
        repo.0.join("cache/unreadable"),
        fs::Permissions::from_mode(0o755),
    )?;
    ran?;
    thread::sleep(Duration::from_millis(200));
    assert_eq!(repo.read(".git/runs")?, "ran\n");
    repo.write("target/visible", "change\n")?;
    wait_for_file(&repo, ".git/runs", "ran\nran\n")?;
    drop(watch);
    Ok(())
}

// why: an unverified commit needs inspection before a passing run can clear the pending state.
// catches: treating an already-landed stray commit like a transient Git error.
#[test]
fn watch_stops_on_unverified_commit() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("owned/file", "mine\n")?;
    repo.write("other", "theirs\n")?;
    let hook = ".git/hooks/pre-commit";
    repo.write(hook, "#!/bin/sh\ngit add -- other\n")?;
    fs::set_permissions(repo.0.join(hook), fs::Permissions::from_mode(0o755))?;
    let flags = [
        "--allow-hooks",
        "--path",
        "owned",
        "--log",
        ".git/events.jsonl",
    ];
    repo.run(&flags, "false", 1)?;
    let mut watch = start_watch(&repo, &flags, "true")?;
    wait_for_file(&repo, ".git/watch-errors", "failed verification")?;
    let started = Instant::now();
    let exit = loop {
        if let Some(exit) = watch.0.try_wait()? {
            break exit;
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "watch retried an unverified commit"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(exit.code(), Some(2));
    assert_eq!(repo.state()?, "failing\n");
    assert_eq!(repo.git(["show", "HEAD:other"])?, "theirs\n");
    Ok(())
}

// why: hooks can modify both the pending tree and the published ref or index.
// catches: invoking Git commit or leaving hooks enabled for update-ref and index writes.
#[test]
fn checkpoints_skip_hooks_by_default() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("owned/file", "mine\n")?;
    repo.write("other", "theirs\n")?;
    for hook in [
        "pre-commit",
        "post-commit",
        "post-index-change",
        "reference-transaction",
    ] {
        let path = format!(".git/hooks/{hook}");
        let command = if hook == "pre-commit" {
            "git add -- other"
        } else {
            "true"
        };
        repo.write(
            &path,
            &format!("#!/bin/sh\necho {hook} >> .git/hooks-ran\n{command}\n"),
        )?;
        fs::set_permissions(repo.0.join(path), fs::Permissions::from_mode(0o755))?;
    }
    repo.run(OWNED, "false", 1)?;
    repo.run(OWNED, "true", 0)?;
    assert_eq!(
        repo.git(["ls-tree", "-r", "--name-only", "HEAD"])?,
        "owned/file\n"
    );
    assert_eq!(repo.git(["diff", "--cached", "--name-only"])?, "");
    assert!(!repo.0.join(".git/hooks-ran").exists());
    Ok(())
}

// why: the first checkpoint in a brand-new repository runs before any `git add`, so
// there is no `.git/index` to copy (review round 3, R3-1).
// catches: preparing the scoped reset on the empty index.lock, which Git rejects as
// "index file smaller than expected".
#[test]
fn first_checkpoint_without_an_index() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.git(["checkout", "-q", "--orphan", "fresh"])?;
    fs::remove_file(repo.0.join(".git/index"))?;
    repo.write("owned/file", "checkpoint\n")?;
    repo.run(OWNED, "false", 1)?;
    repo.run(OWNED, "true", 0)?;
    assert_eq!(repo.git(["rev-list", "--count", "HEAD"])?, "1\n");
    assert_eq!(
        repo.git(["ls-tree", "-r", "--name-only", "HEAD"])?,
        "owned/file\n"
    );
    assert_eq!(repo.git(["diff", "--cached", "--name-only"])?, "");
    assert!(!repo.0.join(".git/index.lock").exists());
    Ok(())
}

// why: detached worktrees and unborn branches both need a recorded checkpoint SHA.
// catches: parsing a branch-shaped commit summary or requiring a parent.
#[test]
fn checkpoints_on_detached_and_unborn_heads() -> io::Result<()> {
    for (checkout, history, flags) in [
        ("--detach", "2\n", OWNED),
        (
            "--detach",
            "2\n",
            &["--allow-hooks", "--path", "owned", "--log", "events.jsonl"],
        ),
        ("--orphan", "1\n", OWNED),
    ] {
        let repo = Repo::new()?;
        if checkout == "--orphan" {
            repo.git(["checkout", checkout, "unborn"])?;
            repo.write("other", "staged\n")?;
            repo.git(["add", "--", "other"])?;
        } else {
            repo.git(["checkout", checkout, "HEAD"])?;
        }
        repo.write("owned/file", "checkpoint\n")?;
        repo.run(flags, "false", 1)?;
        repo.run(flags, "true", 0)?;
        let sha = repo.git(["rev-parse", "HEAD"])?;
        assert_eq!(repo.git(["rev-list", "--count", "HEAD"])?, history);
        assert_eq!(
            repo.git(["ls-tree", "-r", "--name-only", "HEAD"])?,
            "owned/file\n"
        );
        assert_eq!(
            repo.git(["diff", "--cached", "--name-only"])?,
            if checkout == "--orphan" {
                "other\n"
            } else {
                ""
            },
        );
        assert!(
            repo.read("events.jsonl")?
                .contains(&format!(r#""sha":"{}""#, sha.trim()))
        );
    }
    Ok(())
}

// why: a hook can unstage an existing edit or remove an intent-to-add entry.
// catches: diffing only the staged changes still present after commit.
#[test]
fn reports_hook_unstaging_unowned_paths() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.seed(&["tracked"])?;
    repo.write("tracked", "staged\n")?;
    repo.git(["add", "--", "tracked"])?;
    repo.write("intent", "untracked\n")?;
    repo.git(["add", "-N", "--", "intent"])?;
    repo.write("empty", "")?;
    repo.git(["add", "--", "empty"])?;
    repo.write("empty", "unstaged content\n")?;
    repo.write("owned/file", "checkpoint\n")?;
    let hook = ".git/hooks/post-commit";
    repo.write(
        hook,
        "#!/bin/sh\ngit reset -q HEAD -- tracked intent empty && git add -N -- empty\n",
    )?;
    fs::set_permissions(repo.0.join(hook), fs::Permissions::from_mode(0o755))?;
    let flags = ["--allow-hooks", "--path", "owned"];
    repo.run(&flags, "false", 1)?;
    let output = repo.run(&flags, "true", 2)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("\"intent\"")
            && stderr.contains("\"tracked\"")
            && stderr.contains("\"empty\""),
        "{stderr}"
    );
    assert_eq!(repo.state()?, "failing\n");
    assert_eq!(repo.git(["show", "HEAD:owned/file"])?, "checkpoint\n");
    Ok(())
}

// why: a gitlink is the superproject's ownership boundary, even with a populated checkout.
// catches: accepting an existing submodule child and silently doing nothing.
#[test]
fn rejects_submodule_children_but_commits_the_gitlink() -> io::Result<()> {
    let repo = Repo::new()?;
    let submodule = Repo::new()?;
    submodule.seed(&["inner"])?;
    let origin = submodule
        .0
        .to_str()
        .ok_or_else(|| io::Error::other("non-UTF-8 fixture path"))?;
    repo.git([
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "--",
        origin,
        "sub",
    ])?;
    repo.git(["commit", "-qm", "submodule"])?;
    let output = repo.run(&["--path", "sub/inner"], "touch ran", 2)?;
    assert!(String::from_utf8_lossy(&output.stderr).contains("submodule"));
    assert!(!repo.0.join("ran").exists());

    repo.git(["-C", "sub", "config", "user.name", "t"])?;
    repo.git(["-C", "sub", "config", "user.email", "t@t"])?;
    repo.write("sub/inner", "changed\n")?;
    repo.git(["-C", "sub", "commit", "-qam", "new submodule commit"])?;
    repo.run(&["--path", "sub"], "false", 1)?;
    repo.run(&["--path", "sub"], "true", 0)?;
    assert_eq!(
        repo.git(["rev-parse", "HEAD:sub"])?,
        repo.git(["-C", "sub", "rev-parse", "HEAD"])?
    );
    Ok(())
}

// why: the checkpoint must serialize ref and index writes across disjoint slices.
// catches: locking only the individual slice or taking the worktree lock after reading HEAD.
#[test]
fn serializes_concurrent_checkpoints_in_one_worktree() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("a", "first\n")?;
    repo.write("b", "second\n")?;
    repo.run(&["--path", "a"], "false", 1)?;
    repo.run(&["--path", "b"], "false", 1)?;

    let wrapper = r#"#!/bin/sh
case " $* " in
  *" read-tree "*|*" commit --no-quiet "*)
    if [ "$FIRST" = yes ]; then
      touch .git/in-checkpoint
      timeout 4 sh -c 'until test -e .git/release-checkpoint; do sleep 0.02; done' || exit 1
    fi ;;
esac
exec "$REAL_GIT" "$@"
"#;
    let make_command = install_git_wrapper(&repo, wrapper)?;
    let start = |owned, first, test| {
        make_command()
            .env("FIRST", first)
            .args([
                "run",
                "--path",
                owned,
                "--lock-timeout-s",
                "3",
                "--",
                "sh",
                "-c",
                test,
            ])
            .spawn()
            .map(WatchProcess)
    };
    let mut first = start("a", "yes", "true")?;
    wait_for_file(&repo, ".git/in-checkpoint", "")?;
    let mut second = start("b", "no", "touch .git/second-tested")?;
    wait_for_file(&repo, ".git/second-tested", "")?;
    thread::sleep(Duration::from_millis(250));
    let before_release = second.0.try_wait()?;
    repo.write(".git/release-checkpoint", "")?;
    assert!(first.0.wait()?.success());
    assert!(second.0.wait()?.success());
    assert!(
        before_release.is_none(),
        "second checkpoint finished while the first held the lock"
    );
    assert_eq!(repo.git(["ls-tree", "-r", "--name-only", "HEAD^"])?, "a\n");
    assert_eq!(
        repo.git(["ls-tree", "-r", "--name-only", "HEAD"])?,
        "a\nb\n"
    );
    assert_eq!(repo.git(["diff", "--cached", "--name-only"])?, "");
    Ok(())
}

// why: a ref-only writer can advance HEAD even while the real index is locked.
// catches: unconditionally publishing a checkpoint or changing the index before the ref update wins.
#[test]
fn preserves_index_when_head_moves_during_checkpoint() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.write("owned/file", "checkpoint\n")?;
    repo.write("other", "staged\n")?;
    repo.git(["add", "--", "other"])?;
    repo.run(OWNED, "false", 1)?;
    let index = repo.git(["ls-files", "--stage"])?;
    let make_command = install_git_wrapper(
        &repo,
        r#"#!/bin/sh
case " $* " in
  *" update-ref -m greenpoint checkpoint "*|*" commit --no-quiet "*)
    tree=$("$REAL_GIT" rev-parse 'HEAD^{tree}') || exit 1
    other=$("$REAL_GIT" commit-tree "$tree" -p HEAD -m intervening) || exit 1
    "$REAL_GIT" update-ref HEAD "$other" || exit 1 ;;
esac
exec "$REAL_GIT" "$@"
"#,
    )?;
    let output = make_command()
        .args([
            "run",
            "--path",
            "owned",
            "--log",
            "events.jsonl",
            "--",
            "true",
        ])
        .output()?;
    assert_eq!(repo.git(["log", "-1", "--format=%s"])?, "intervening\n");
    assert_eq!(repo.git(["ls-files", "--stage"])?, index);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("update-ref"));
    assert_eq!(repo.state()?, "failing\n");
    assert!(!repo.0.join(".git/index.lock").exists());
    repo.run(OWNED, "true", 0)?;
    assert_eq!(repo.git(["show", "HEAD:owned/file"])?, "checkpoint\n");
    Ok(())
}

fn install_git_wrapper<'a>(
    repo: &'a Repo,
    wrapper: &str,
) -> io::Result<impl Fn() -> Command + use<'a>> {
    let git = Command::new("sh").args(["-c", "command -v git"]).output()?;
    let git = std::str::from_utf8(&git.stdout)
        .map_err(io::Error::other)?
        .trim()
        .to_owned();
    repo.write(".git/bin/git", wrapper)?;
    fs::set_permissions(
        repo.0.join(".git/bin/git"),
        fs::Permissions::from_mode(0o755),
    )?;
    let path = std::env::join_paths(std::iter::once(repo.0.join(".git/bin")).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .map_err(io::Error::other)?;
    Ok(move || {
        let mut command = repo.command(env!("CARGO_BIN_EXE_greenpoint"));
        command.env("PATH", &path).env("REAL_GIT", &git);
        command
    })
}

// why: the private index is seeded from HEAD, whose tracked files may be absent by design.
// catches: mistaking an omitted sparse-checkout file for an owned deletion.
#[test]
fn preserves_owned_files_omitted_by_sparse_checkout() -> io::Result<()> {
    let repo = Repo::new()?;
    repo.seed(&["src/visible/edit", "src/hidden/keep", "other/file"])?;
    repo.git(["sparse-checkout", "set", "src/visible"])?;
    assert!(repo.0.join("src/visible/edit").is_file());
    assert!(!repo.0.join("src/hidden/keep").exists());
    repo.write("src/visible/edit", "changed\n")?;
    repo.run(&["--path", "src"], "false", 1)?;
    repo.run(&["--path", "src"], "true", 0)?;
    assert_eq!(
        repo.git(["diff-tree", "--no-commit-id", "--name-status", "-r", "HEAD"])?,
        "M\tsrc/visible/edit\n"
    );
    assert_eq!(
        repo.git(["ls-files", "-t"])?,
        "S other/file\nS src/hidden/keep\nH src/visible/edit\n"
    );
    assert_eq!(repo.git(["status", "--short"])?, "");
    Ok(())
}
