# greenpoint

greenpoint runs a test command for a named slice of a Git repository and commits only the paths that slice owns when a failing slice starts passing.

> Early. Used in one person's agent workflow. Unix only; tested on Linux, not yet on macOS.

When several coding agents share a Git worktree, a normal `git commit` can sweep in another agent's staged files or unrelated edits. Waiting until the end of a run loses the moment a test first passed.

greenpoint separates work into slices. A slice is a set of owned files or directories with its own state file and lock. When a failing slice passes, greenpoint writes a checkpoint: a Git commit built in a private index containing only changes inside those owned paths.

By default, a checkpoint does not write to the worktree, changes Git's index only inside the owned paths, and moves only the current worktree's `HEAD`.

## Install

With Nix, run greenpoint directly or add `github:mikenrafter/greenpoint` as a flake input. The flake exports `packages.<system>.greenpoint` and `default` with `git` wrapped on `PATH`.

```sh
nix run github:mikenrafter/greenpoint -- --help # run from GitHub
nix run . -- --help                             # run from a local checkout
```

Without Nix, build with Rust 1.89 or later and a C linker, with `git` on `PATH` at runtime:

```sh
cargo install --locked --path . # installs greenpoint into ~/.cargo/bin
```

## Usage

Run greenpoint inside the Git worktree. This sets up a failing test and leaves another agent's staged edit and untracked file outside `src/parser`:

```sh
mkdir -p src/parser src/other
printf '#!/bin/sh\nexit 1\n' > src/parser/parse.sh && chmod +x src/parser/parse.sh
echo a > src/other/work.txt && git add -A && git commit -qm init
echo b > src/other/work.txt && git add src/other/work.txt  # another agent's staged edit
echo wip > src/other/wip.txt                               # another agent's untracked file
```

```sh
# 1. Record a failing run for src/parser
greenpoint run --path src/parser --log /tmp/events.jsonl \
  --trailer 'Test-Phase: green' -- ./src/parser/parse.sh

# 2. Make the test pass (sed -i 's/exit 1/exit 0/' src/parser/parse.sh) and run again
greenpoint run --path src/parser --log /tmp/events.jsonl \
  --trailer 'Test-Phase: green' -- ./src/parser/parse.sh
```

`git show --stat` and `git status --short` after step 2 show only `src/parser/parse.sh` in the commit, while the other agent's edits stay untouched:

```text
commit 6edea09a703721db948a906d93f730b579e39338 (HEAD -> main)
Author: Demo <demo@example.com>
Date:   Fri Nov 27 10:59:41 2026 +0000

    greenpoint: tests pass

    Test-Phase: green

 src/parser/parse.sh | 2 +-
 1 file changed, 1 insertion(+), 1 deletion(-)
```

```text
M  src/other/work.txt
?? src/other/wip.txt
```

`run` exits 0 on pass, 1 on fail, and 2 on a greenpoint error. Use `--quiet` to hide child output, `--message TEXT` to change the default commit message (`greenpoint: tests pass`), and repeatable `--trailer 'K: V'` for Git trailers. `--dry-run` updates state and the event log without staging or committing and allows omitting `--path`. Git uses its configured author.

To re-run on file changes, use `watch`:

```sh
greenpoint watch --path src/parser --watch src/parser --ext sh --interval-ms 200 \
  -- ./src/parser/parse.sh
```

`watch` runs once at startup, then polls every 500 ms (`--interval-ms`) for creations, edits, and deletions under `--watch DIR` (default `.`). Filter with repeatable `--ext rs` or `--ext .rs`. Watch skips symlinks, the event log, Git metadata, and untracked `.gitignore` matches; it prunes ignored directories and checks tracked files inside them separately. Put generated directories such as `target/` in `.gitignore` so builds do not retrigger the command. When a run or a scan fails for a transient reason, `watch` retries with backoff up to 5 seconds.

## How checkpoints work

Each slice is in one of three states. A run moves it like this; the event log's `action` field is in brackets.

| State before | Command passes | Command fails |
| --- | --- | --- |
| Unknown | Passing (`none`) | Failing (`log`) |
| Passing | Passing (`none`) | Failing (`log`) |
| Failing | Passing, with a checkpoint (`commit`) | Failing (`none`) |

State and locks live under `$(git rev-parse --git-dir)/greenpoint/`. By default, a slice is identified by a hash of its sorted, normalized owned paths; pass `--slice NAME` for an explicit name and reuse it across runs. Missing or corrupt state starts as Unknown. A clean scope or `--dry-run` moves to Passing without committing, and logs `commit` with `"sha":null`.

Commands run unlocked. Before applying a result, greenpoint locks the slice and re-reads state; a worktree lock serializes checkpoints across slices. `--lock-timeout-s` bounds each wait (default 600 seconds; 0 tries once). Git's own `index.lock` is not waited for: if another Git command holds it, the checkpoint fails and the slice stays Failing.

`--path` accepts repeatable literal files or directories below the repository root, absolute or relative to the caller's directory. Each path must exist in the worktree, index, or `HEAD`, sit outside Git metadata, and not descend through a symlink or into a submodule. Own a submodule gitlink by naming its directory, or own files inside a submodule from that submodule's worktree. A default checkpoint replaces staged entries within the owned paths.

Checkpoints skip Git hooks by default because a hook, such as a formatter running `git add -A`, can stage or unstage files outside the slice. Pass `--allow-hooks` to run Git's commit hooks; greenpoint then checks that the commit and the index changed only inside the owned paths. If either changed outside them, greenpoint exits 2, keeps the slice Failing, and prints the commit ID and the paths so you can reset or amend. It does not check worktree files a hook edits without staging. The commit stays in history. The next passing run finds nothing left to commit and moves the slice to Passing, so deal with the commit first. `watch` stops on this error.

Pass `--log FILE` outside owned paths to append one JSON Lines record per step (`time` in RFC 3339 UTC, `state_before`, `state_after`, `outcome`, `action`, `sha`, `exit_code`). Skipped, rejected, or unverified commits log `"sha":null`; signal-terminated commands log `"exit_code":null`.

```json
{"time":"2026-11-27T10:59:41Z","state_before":"unknown","state_after":"failing","outcome":"fail","action":"log","sha":null,"exit_code":1}
{"time":"2026-11-27T10:59:41Z","state_before":"failing","state_after":"passing","outcome":"pass","action":"commit","sha":"6edea09a703721db948a906d93f730b579e39338","exit_code":0}
```

## Limits

Each agent needs exclusive ownership of its paths. A checkpoint commits the current worktree contents of owned paths, including in-progress edits from another process.

If greenpoint is killed after it moves `HEAD` but before it installs the new index, it leaves Git's `index.lock` behind and the index still holds the owned paths' old entries. Confirm no Git process is running, remove the lock, and run `git reset -q -- <owned paths>`. If it is killed after that, the slice state can stay Failing; the next passing run finds nothing to commit and moves to Passing. The event log can miss that checkpoint, so pass `--trailer 'Test-Phase: green'` and list checkpoints with `git log --grep='^Test-Phase: green$'`.

## For agents and contributors

The crate has no third-party Rust dependencies and uses `flake.nix` for Nix builds and checks. `CLAIM(name)` comments name a guarantee and the tests that prove it.

```sh
cargo test --locked # 4 unit tests, 27 CLI tests
```

| Path | Role |
| --- | --- |
| `src/cli.rs` | Argument parsing and usage |
| `src/state.rs` | State machine and slice lock |
| `src/repository.rs` | Path checks, commits, hook verification |
| `src/watch.rs` | Polling loop and snapshots |
| `src/event.rs` | JSON Lines event writer |
| `tests/cli.rs` | CLI integration tests |

## Credits

Inspired by [savepoint](https://github.com/NamtaoProductions/savepoint) by Namtao Productions. greenpoint is a separate tool, not a fork.

## License

MIT; see [LICENSE](LICENSE).
