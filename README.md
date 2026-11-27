# greenpoint

Greenpoint runs a command and commits selected paths when the command starts passing after a failure.

It is a trial tool for the green phase of a test slice. Each checkpoint records the passing change in Git while keeping edits from other slices out of the commit.

## Build

On Linux with Nix, run this from the crate directory.

```sh
nix shell nixpkgs#cargo nixpkgs#rustc nixpkgs#gcc -c cargo build --locked
```

Without Nix, run `cargo build --locked` with Rust 1.89 or later and a C linker. Git must be on PATH at runtime.

## Run a command

Run Greenpoint from the Git worktree. Replace `greenpoint` with the path to the built binary if it is outside PATH.

```sh
greenpoint run --path src --log /tmp/slice-events.jsonl \
  --trailer 'Test-Phase: green' -- cargo test
```

Run the same command again after fixing a failing test. `--path` accepts repeatable literal files or directories below the repository root. Use absolute paths or paths relative to the caller's directory. A path must exist in the worktree, index, or HEAD, and resolve below the repository root, outside the Git directories. You can own a submodule gitlink by naming the submodule directory. Name a file inside a submodule from that submodule's worktree. `--message` defaults to `greenpoint: tests pass`. Repeat `--trailer 'K: V'` to append more trailer lines. Git uses its configured author.

Checkpoints skip Git hooks by default. Git builds the commit in a private index, keeping other slices' staged changes separate. Skipping hooks also prevents a formatter hook that runs `git add -A` from adding paths outside the slice. Pass `--allow-hooks` to use Git's normal commit hooks. Greenpoint then checks the resulting commit and index. If a hook changed paths outside the slice, Greenpoint exits 2, keeps the slice Failing, and reports the commit ID and affected paths. Inspect the commit and index before you reset or amend.

`run` exits 0 on a passing command, 1 on a failing command, and 2 on a Greenpoint error. `--quiet` suppresses the child command's output. `--dry-run` updates the state and optional event log without staging or committing and allows omitting `--path`.

## Watch files

```sh
greenpoint watch --path src --watch . --ext rs --ext toml -- cargo test
```

`watch` runs the command once at startup, then on any matching file creation, modification, or deletion detected by comparing snapshots. It polls every 500 milliseconds by default. Set `--interval-ms` to change that. Use `--ext rs` or `--ext .rs` to filter by extension. With no filter, watch checks all regular files except the event log and files under `.git` or other Git metadata directories. Watch skips symlinks and untracked files matched by Git ignore rules. It prunes ignored directories and checks tracked files inside them separately. Add generated directories such as `target/` to `.gitignore` to exclude their untracked contents. Watch retries transient failures with backoff.

## State and events

| Before | Command passes | Command fails |
| --- | --- | --- |
| Unknown | Passing, establish a baseline | Failing, log transition |
| Passing | Passing | Failing, log transition |
| Failing | Passing, commit owned changes | Failing |

Each slice stores its state and lock in a directory under `$(git rev-parse --git-dir)/greenpoint/`. The default slice is identified by the sorted, normalized owned paths. Use `--slice NAME` for an explicit identity and pass the same name throughout a test slice. A missing or corrupt slice state starts as Unknown.

Commands run outside the lock. Greenpoint acquires it again and reads the latest slice state before applying the result. A separate worktree lock serializes checkpoints across slices. Set `--lock-timeout-s` to bound the wait for each lock (600 seconds by default). Use 0 to try once.

A clean scope or a dry run moves to Passing without a commit. On a default checkpoint, the commit replaces staged entries within the owned paths.

`--log FILE` appends one JSON line for every step. Place the log outside all owned paths. Its fields are `time` (RFC 3339 UTC), `state_before`, `state_after`, `outcome`, `action`, `sha`, and `exit_code`. The action records the transition's intent. A skipped, rejected, or unverified commit has a null SHA. A command terminated by a signal has a null exit code.

## Limits

Give each agent exclusive ownership of its paths. A checkpoint includes the current worktree content in those paths, including any edits another process is still making.

A crash after Greenpoint advances `HEAD` can leave the index, slice state, or event log out of date. A crash while Git's index is locked can leave `index.lock` behind. Add `--trailer 'Test-Phase: green'` so a ledger can recover the commit from Git history.

## Credits

The idea comes from [savepoint](https://github.com/NamtaoProductions/savepoint) by Namtao Productions.

## License

MIT. See the [repository license](LICENSE).
