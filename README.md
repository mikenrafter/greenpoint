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

Run the same command again after fixing a failing test. `--path` accepts repeatable literal files or directories below the repository root. Use absolute paths or paths relative to the caller's directory. A path must exist in the worktree, index, or HEAD, and resolve below the repository root, outside the Git directories. `--message` defaults to `greenpoint: tests pass`. Repeat `--trailer 'K: V'` to append more trailer lines. Git uses its configured author and hooks.

`run` exits 0 on a passing command, 1 on a failing command, and 2 on a Greenpoint error. `--quiet` suppresses the child command's output. `--dry-run` updates the state and optional event log without staging or committing and allows omitting `--path`.

## Watch files

```sh
greenpoint watch --path src --watch . --ext rs --ext toml -- cargo test
```

`watch` runs the command once at startup, then on any matching file creation, modification, or deletion detected by comparing snapshots. It polls every 500 milliseconds by default. Set `--interval-ms` to change that. Use `--ext rs` or `--ext .rs` to filter by extension. With no filter, watch checks all regular files except the event log and files under `.git`, Git metadata directories, or `target`. It also skips symlinks and untracked files matched by Git ignore rules. Watch retries transient failures with backoff.

## State and events

| Before | Command passes | Command fails |
| --- | --- | --- |
| Unknown | Passing, establish a baseline | Failing, log transition |
| Passing | Passing | Failing, log transition |
| Failing | Passing, commit owned changes | Failing |

Each slice stores its state and lock in a directory under `$(git rev-parse --git-dir)/greenpoint/`. The default slice is identified by the sorted, normalized owned paths. Use `--slice NAME` for an explicit identity and pass the same name throughout a test slice. A missing or corrupt slice state starts as Unknown.

Commands run outside the lock. Greenpoint acquires it again and reads the latest slice state before applying the result. The lock wait is bounded by `--lock-timeout-s` (600 seconds by default). Use 0 to try once.

A clean scope or a dry run moves to Passing without a commit. Greenpoint checks the new commit and index for changes outside the owned paths. If verification fails, it exits 2, keeps the slice Failing, and reports the commit ID and any stray paths it finds. Inspect the commit and index and decide whether to reset or amend.

`--log FILE` appends one JSON line for every step. Place the log outside all owned paths. Its fields are `time` (RFC 3339 UTC), `state_before`, `state_after`, `outcome`, `action`, `sha`, and `exit_code`. The action records the transition's intent. A skipped, rejected, or unverified commit has a null SHA. A command terminated by a signal has a null exit code.

## Limits

Give each agent exclusive ownership of its paths. A checkpoint includes the current worktree content in those paths, including any edits another process is still making.

A crash after Git creates a commit can leave the slice Failing and omit the event log entry. Add `--trailer 'Test-Phase: green'` so a ledger can recover the commit from Git history.

## Credits

The idea comes from [savepoint](https://github.com/NamtaoProductions/savepoint) by Namtao Productions.

## License

MIT. See the [repository license](LICENSE).
